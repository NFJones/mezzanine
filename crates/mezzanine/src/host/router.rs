//! Principal-scoped session selection and transactional remote provisioning.
//!
//! This owner composes durable leases, the live registry, and
//! `SessionSupervisor`. Remote creation reserves a pending lease before process
//! allocation, activates only after the runtime is ready, and records a safe
//! terminal failure when startup fails. Resolution filters authority before
//! matching targets so unauthorized callers cannot infer lease existence.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mez_core::ids::SessionId;
use mez_mux::layout::Size;
use mez_mux::session::Session;
use sha2::{Digest, Sha256};

use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
use crate::error::{MezError, MezErrorKind, Result};
use crate::host::session::{
    SessionFactoryRequest, SessionRuntimeConfig, SessionRuntimeHandle, SessionRuntimeLimits,
    SessionRuntimeStartup, SessionSocketPublication, SessionSupervisor, SessionSupervisorSnapshot,
    SessionSupervisorState,
};
use crate::host::shell::ResolvedShell;
use crate::runtime::{
    AuxiliarySocketKind, auxiliary_socket_path_for_control_socket, hosted_session_socket_path,
};
use crate::security::remote::{RemotePrincipal, RemoteSessionAttachScope};
use crate::storage::lease::{
    LeaseGarbageCollectionPolicy, LeaseGarbageCollectionPreview, LeaseReservation,
    LeaseReservationRequest, RemoteSessionLease, RemoteSessionLeaseRepository,
    RemoteSessionLeaseState, default_remote_session_lease_directory,
};
use crate::storage::local_assignment::{
    LocalAssignmentCheckpoint, LocalAssignmentReservationRequest, LocalSessionAssignment,
    LocalSessionAssignmentRepository, LocalSessionAssignmentState,
    default_local_assignment_directory,
};
use crate::storage::registry::{SessionRecord, SessionRegistry, resolve_session_record_target};
use crate::storage::snapshot::{SnapshotRepository, SnapshotRestoreExt};

static NEXT_ROUTED_SESSION_ID: AtomicU64 = AtomicU64::new(1);
const REMOTE_REPLAY_WAIT: Duration = Duration::from_secs(5);
const REMOTE_CREATE_RATE_WINDOW: Duration = Duration::from_secs(60);
const REMOTE_CREATE_RATE_LIMIT: usize = 32;
const MAX_TRACKED_CREATE_PRINCIPALS: usize = 4096;

/// Construction inputs shared by local and remote supervised sessions.
#[derive(Debug, Clone)]
pub(crate) struct HostSessionRouterConfig {
    pub(crate) runtime_root: std::path::PathBuf,
    pub(crate) owner_uid: u32,
    pub(crate) config_root: std::path::PathBuf,
    pub(crate) config_layers: Vec<ConfigLayer>,
    pub(crate) shell: ResolvedShell,
    pub(crate) max_sessions: usize,
    pub(crate) max_live_sessions: usize,
    pub(crate) default_session_policy: HostDefaultSessionPolicy,
    pub(crate) default_lease_lifetime_seconds: u64,
}

/// Existing-session selection behavior for protocol-v3 `default` intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostDefaultSessionPolicy {
    MostRecentAttachable,
    None,
}

/// Shared admission lifecycle for every local and remote host front door.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum HostAdmissionState {
    Serving = 0,
    Draining = 1,
    Stopped = 2,
}

impl HostAdmissionState {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Serving,
            1 => Self::Draining,
            _ => Self::Stopped,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Serving => "serving",
            Self::Draining => "draining",
            Self::Stopped => "stopped",
        }
    }
}

/// Inputs normalized before one remote create transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteSessionCreateRequest {
    pub(crate) name: Option<String>,
    pub(crate) idempotency_key: String,
    pub(crate) size: Size,
}

/// Caller-scoped launch inputs accepted only through the owner-authenticated
/// local host management socket.
#[derive(Debug, Clone)]
pub(crate) struct LocalSessionLaunchContext {
    pub(crate) current_directory: std::path::PathBuf,
    pub(crate) shell: ResolvedShell,
    pub(crate) size: Size,
    pub(crate) config_layers: Vec<ConfigLayer>,
    pub(crate) environment: Option<Vec<(String, String)>>,
}

/// Durable and live binding selected for one authenticated remote connection.
#[derive(Debug, Clone)]
pub(crate) struct RemoteSessionBinding {
    pub(crate) lease: RemoteSessionLease,
    pub(crate) runtime: SessionRuntimeHandle,
}

/// Pending remote create retained until routed actor initialization succeeds.
pub(crate) struct RemoteSessionProvisioning {
    leases: RemoteSessionLeaseRepository,
    supervisor: SessionSupervisor,
    authority_epoch: Arc<tokio::sync::watch::Sender<u64>>,
    lease: RemoteSessionLease,
    runtime: Option<SessionRuntimeHandle>,
    committed: bool,
}

impl RemoteSessionProvisioning {
    fn pending(
        leases: RemoteSessionLeaseRepository,
        supervisor: SessionSupervisor,
        authority_epoch: Arc<tokio::sync::watch::Sender<u64>>,
        lease: RemoteSessionLease,
    ) -> Self {
        Self {
            leases,
            supervisor,
            authority_epoch,
            lease,
            runtime: None,
            committed: false,
        }
    }

    fn active(binding: RemoteSessionBinding) -> Self {
        Self {
            leases: RemoteSessionLeaseRepository::new(std::path::PathBuf::new()),
            supervisor: SessionSupervisor::default(),
            authority_epoch: Arc::new(tokio::sync::watch::channel(0).0),
            lease: binding.lease,
            runtime: Some(binding.runtime),
            committed: true,
        }
    }

    pub(crate) fn lease(&self) -> &RemoteSessionLease {
        &self.lease
    }

    pub(crate) fn runtime(&self) -> Result<&SessionRuntimeHandle> {
        self.runtime.as_ref().ok_or_else(|| {
            MezError::invalid_state("remote session provisioning runtime is unavailable")
        })
    }

    pub(crate) fn commit(mut self) -> Result<RemoteSessionBinding> {
        if !self.committed {
            // Activation completes the reservation this provisioning owns, so it
            // reuses the reservation instant instead of sampling the wall clock
            // again: a second sample can name an earlier second than the
            // reservation and would be rejected as a stale lease update.
            let reservation_unix_seconds = self.lease.updated_at_unix_seconds;
            self.lease = self.leases.activate(
                &self.lease.lease_id,
                self.lease.boot_generation,
                self.lease.lease_generation,
                reservation_unix_seconds,
            )?;
            self.authority_epoch.send_modify(|epoch| {
                *epoch = epoch.saturating_add(1);
            });
            self.committed = true;
        }
        Ok(RemoteSessionBinding {
            lease: self.lease.clone(),
            runtime: self.runtime.take().ok_or_else(|| {
                MezError::invalid_state("remote session provisioning runtime is unavailable")
            })?,
        })
    }

    fn set_runtime(&mut self, runtime: SessionRuntimeHandle) {
        self.runtime = Some(runtime);
    }
}

impl Drop for RemoteSessionProvisioning {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let now = follow_up_instant_unix_seconds(self.lease.updated_at_unix_seconds);
        let _ = self.leases.mark_failed(
            &self.lease.lease_id,
            self.lease.boot_generation,
            self.lease.lease_generation,
            now,
            "remote session provisioning ended before routed initialization committed".to_string(),
        );
        let supervisor = self.supervisor.clone();
        let session_id = self.lease.session_id.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = supervisor.stop(&session_id, true).await;
            });
        }
    }
}

/// Secret-free durable state summary returned by host reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostReconciliationReport {
    pub(crate) boot_generation: u64,
    pub(crate) pending: usize,
    pub(crate) active: usize,
    pub(crate) recoverable: usize,
    pub(crate) released: usize,
    pub(crate) revoked: usize,
    pub(crate) failed: usize,
    pub(crate) snapshot_cleanup_pending: usize,
    pub(crate) pruned_registry_records: usize,
}

/// Result of one safe lease garbage-collection preview or application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostLeaseGarbageCollectionReport {
    pub(crate) preview: LeaseGarbageCollectionPreview,
    pub(crate) applied: bool,
    pub(crate) deleted_snapshot_ids: Vec<String>,
    pub(crate) retained_snapshot_ids: Vec<String>,
}

/// Result of one reference-checked snapshot cleanup reconciliation pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostSnapshotCleanupReport {
    pub(crate) deleted_snapshot_ids: Vec<String>,
    pub(crate) retained_snapshot_ids: Vec<String>,
    pub(crate) failed_deletions: usize,
}

/// Shared host owner for local discovery and remote durable routing.
#[derive(Debug, Clone)]
pub(crate) struct HostSessionRouter {
    config: HostSessionRouterConfig,
    supervisor: SessionSupervisor,
    registry: SessionRegistry,
    local_assignments: LocalSessionAssignmentRepository,
    leases: RemoteSessionLeaseRepository,
    creation_lock: Arc<tokio::sync::Mutex<()>>,
    create_admission: Arc<Mutex<HashMap<String, PrincipalCreateAdmission>>>,
    admission_state: Arc<AtomicU8>,
    authority_epoch: Arc<tokio::sync::watch::Sender<u64>>,
    terminal_runtime_cleanup: Arc<Mutex<HashSet<String>>>,
}

#[derive(Debug, Clone, Copy)]
struct PrincipalCreateAdmission {
    window_started: Instant,
    attempts: usize,
}

impl HostSessionRouter {
    pub(crate) fn new(config: HostSessionRouterConfig) -> Self {
        let registry = SessionRegistry::new(config.runtime_root.clone(), config.owner_uid);
        let local_assignments = LocalSessionAssignmentRepository::new(
            default_local_assignment_directory(&config.config_root),
        );
        let leases = RemoteSessionLeaseRepository::new(default_remote_session_lease_directory(
            &config.config_root,
        ));
        let completion_leases = leases.clone();
        let completion_local_assignments = local_assignments.clone();
        let supervisor = SessionSupervisor::with_runtime_completion_handler(move |completion| {
            reconcile_runtime_completion(
                &completion_leases,
                &completion_local_assignments,
                completion,
            )
        });
        let (authority_epoch, _) = tokio::sync::watch::channel(0);
        Self {
            config,
            supervisor,
            registry,
            local_assignments,
            leases,
            creation_lock: Arc::new(tokio::sync::Mutex::new(())),
            create_admission: Arc::new(Mutex::new(HashMap::new())),
            admission_state: Arc::new(AtomicU8::new(HostAdmissionState::Serving as u8)),
            authority_epoch: Arc::new(authority_epoch),
            terminal_runtime_cleanup: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Shares the existing native cleanup supervisor with the outer CLI owner.
    /// This does not transfer sockets, listener/pair policy or session authority.
    pub(crate) fn native_cleanup_owner(&self) -> SessionSupervisor {
        self.supervisor.clone()
    }

    /// Subscribes to live lease-authority transitions for routed connection
    /// fencing and nearest-expiry rescheduling.
    pub(crate) fn authority_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.authority_epoch.subscribe()
    }

    /// Returns the duration until the nearest finite non-terminal lease expiry.
    pub(crate) fn time_until_next_lease_expiry(&self) -> Result<Option<Duration>> {
        let now = current_unix_seconds()?;
        let expiry = self
            .leases
            .list()?
            .into_iter()
            .filter(|lease| !lease.state.is_garbage_collectable())
            .filter_map(|lease| lease.expires_at_unix_seconds)
            .min()
            .map(|expires_at| Duration::from_secs(expires_at.saturating_sub(now)));
        let cleanup_pending = !self
            .terminal_runtime_cleanup
            .lock()
            .map_err(|_| MezError::invalid_state("terminal runtime cleanup lock was poisoned"))?
            .is_empty();
        Ok(match (expiry, cleanup_pending) {
            (Some(delay), true) => Some(delay.min(Duration::from_secs(1))),
            (None, true) => Some(Duration::from_secs(1)),
            (delay, false) => delay,
        })
    }

    /// Revalidates the exact lease selected when a routed connection was
    /// initialized. Checkpoint-only generation changes intentionally do not
    /// invalidate otherwise unchanged active authority.
    pub(crate) fn validate_bound_lease(
        &self,
        principal: &RemotePrincipal,
        binding: &RemoteSessionLease,
    ) -> Result<()> {
        let current = self
            .leases
            .get(&binding.lease_id)?
            .ok_or_else(|| MezError::forbidden("remote session lease no longer exists"))?;
        let now = current_unix_seconds()?;
        let principal_may_attach = match principal.host_routing.session_attach_scope {
            RemoteSessionAttachScope::Own | RemoteSessionAttachScope::Shared => {
                current.owner_principal_id == principal.trust_record_id
            }
            RemoteSessionAttachScope::All => true,
        };
        if current.state != RemoteSessionLeaseState::Active
            || current.session_id != binding.session_id
            || current.owner_principal_id != binding.owner_principal_id
            || !principal_may_attach
            || current.boot_generation != binding.boot_generation
            || current
                .expires_at_unix_seconds
                .is_some_and(|expires_at| expires_at <= now)
        {
            return Err(MezError::forbidden(
                "remote session lease authority is no longer valid",
            ));
        }
        Ok(())
    }

    /// Waits for in-flight serialized admission to settle, then fences all
    /// later create, attach, and recovery operations across cloned routers.
    pub(crate) async fn begin_draining(&self) -> Result<()> {
        self.start_draining()?;
        let _creation = self.creation_lock.lock().await;
        Ok(())
    }

    /// Fences new admissions immediately. Callers then await `begin_draining`
    /// while continuing to poll already admitted work to completion.
    pub(crate) fn start_draining(&self) -> Result<()> {
        loop {
            match self.admission_state() {
                HostAdmissionState::Serving => {
                    if self
                        .admission_state
                        .compare_exchange(
                            HostAdmissionState::Serving as u8,
                            HostAdmissionState::Draining as u8,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return Ok(());
                    }
                }
                HostAdmissionState::Draining => return Ok(()),
                HostAdmissionState::Stopped => {
                    return Err(MezError::conflict(
                        "host session admission has already stopped",
                    ));
                }
            }
        }
    }

    /// Marks the completed terminal lifecycle after all supervised runtimes
    /// have settled.
    pub(crate) fn mark_stopped(&self) -> Result<()> {
        match self.admission_state() {
            HostAdmissionState::Draining | HostAdmissionState::Stopped => {
                self.admission_state
                    .store(HostAdmissionState::Stopped as u8, Ordering::Release);
                Ok(())
            }
            HostAdmissionState::Serving => Err(MezError::invalid_state(
                "host session admission must drain before stopping",
            )),
        }
    }

    pub(crate) fn admission_state(&self) -> HostAdmissionState {
        HostAdmissionState::from_u8(self.admission_state.load(Ordering::Acquire))
    }

    fn require_serving(&self) -> Result<()> {
        match self.admission_state() {
            HostAdmissionState::Serving => Ok(()),
            HostAdmissionState::Draining => Err(MezError::conflict(
                "host is draining and is not accepting session operations",
            )),
            HostAdmissionState::Stopped => Err(MezError::conflict(
                "host has stopped accepting session operations",
            )),
        }
    }

    /// Advances the durable boot generation before either host listener starts.
    pub(crate) fn reconcile_startup(&self) -> Result<HostReconciliationReport> {
        SnapshotRepository::new(self.config.config_root.join("layouts"))
            .reconcile_publication_temporaries()?;
        if self.supervisor.local_custody_enabled() {
            SnapshotRepository::new(self.config.config_root.join("host-checkpoints"))
                .reconcile_publication_temporaries()?;
        }
        let now = current_unix_seconds()?;
        self.leases.advance_boot_generation(now)?;
        let _ = self.leases.expire_due(now)?;
        self.local_assignments.advance_boot_generation(now)?;
        self.reconcile()
    }

    /// Prunes stale live discovery and reports current durable lease states.
    pub(crate) fn reconcile(&self) -> Result<HostReconciliationReport> {
        let pruned_registry_records = self.registry.prune_stale()?;
        self.reconcile_active_leases_without_runtimes()?;
        let leases = self.leases.list()?;
        let mut report = HostReconciliationReport {
            boot_generation: self.leases.boot_generation()?,
            pending: 0,
            active: 0,
            recoverable: 0,
            released: 0,
            revoked: 0,
            failed: 0,
            snapshot_cleanup_pending: self.leases.snapshot_cleanup_candidates()?.len(),
            pruned_registry_records,
        };
        for lease in leases {
            match lease.state {
                RemoteSessionLeaseState::Pending => report.pending += 1,
                RemoteSessionLeaseState::Active => report.active += 1,
                RemoteSessionLeaseState::Recoverable => report.failed += 1,
                RemoteSessionLeaseState::Released => report.released += 1,
                RemoteSessionLeaseState::Revoked => report.revoked += 1,
                RemoteSessionLeaseState::Failed => report.failed += 1,
            }
        }
        Ok(report)
    }

    fn reconcile_active_leases_without_runtimes(&self) -> Result<()> {
        for lease in self
            .leases
            .list()?
            .into_iter()
            .filter(|lease| lease.state == RemoteSessionLeaseState::Active)
        {
            if !self.supervisor.contains(&lease.session_id)? {
                reconcile_active_lease_after_runtime_exit(
                    &self.leases,
                    lease,
                    "supervised runtime was absent during host reconciliation".to_string(),
                )?;
            }
        }
        Ok(())
    }

    /// Creates one fresh local supervised session and publishes compatibility discovery.
    #[allow(
        dead_code,
        reason = "compatibility callers and focused tests still use daemon-scoped launch defaults"
    )]
    pub(crate) async fn create_local(
        &self,
        name: Option<String>,
        size: Size,
    ) -> Result<SessionRecord> {
        self.create_local_with_context(name, self.compatibility_local_launch_context(size)?)
            .await
    }

    /// Creates one local session using context captured by the invoking CLI.
    pub(crate) async fn create_local_with_context(
        &self,
        name: Option<String>,
        context: LocalSessionLaunchContext,
    ) -> Result<SessionRecord> {
        let _creation = self.creation_lock.lock().await;
        self.require_serving()?;
        self.create_local_locked(name, context).await
    }

    /// Resolves the current primary-attachable local session or creates one
    /// while holding the same synchronization boundary used by fresh creation.
    #[allow(
        dead_code,
        reason = "compatibility callers and focused tests still use daemon-scoped launch defaults"
    )]
    pub(crate) async fn resolve_or_create_local(&self, size: Size) -> Result<SessionRecord> {
        self.resolve_or_create_local_with_context(self.compatibility_local_launch_context(size)?)
            .await
    }

    /// Resolves an existing local session or creates one from caller context.
    pub(crate) async fn resolve_or_create_local_with_context(
        &self,
        context: LocalSessionLaunchContext,
    ) -> Result<SessionRecord> {
        let _creation = self.creation_lock.lock().await;
        self.require_serving()?;
        match self.resolve_local_locked(None, "primary") {
            Ok(record) => Ok(record),
            Err(error) if error.kind() == MezErrorKind::NotFound => {
                let candidates = self.recoverable_local_candidates(None)?;
                if candidates.is_empty() {
                    self.create_local_locked(None, context).await
                } else {
                    self.recover_local_candidates(candidates).await
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn create_local_locked(
        &self,
        name: Option<String>,
        context: LocalSessionLaunchContext,
    ) -> Result<SessionRecord> {
        validate_local_launch_context(&context)?;
        self.ensure_global_session_capacity().await?;
        let now = current_unix_seconds()?;
        let session_id = next_session_id()?;
        let assignment =
            self.local_assignments
                .reserve_pending(LocalAssignmentReservationRequest {
                    session_id: session_id.clone(),
                    name: name.clone().unwrap_or_else(|| "default".to_string()),
                    default_for_host: true,
                    now_unix_seconds: now,
                })?;
        match self
            .start_local_session(&assignment, name, context, now)
            .await
        {
            Ok((_, Some(record))) => Ok(record),
            Ok((_, None)) => Err(MezError::invalid_state("created session was not published")),
            Err(error) => {
                let _ = self.local_assignments.mark_failed(
                    &assignment.session_id,
                    assignment.boot_generation,
                    assignment.assignment_generation,
                    follow_up_instant_unix_seconds(assignment.updated_at_unix_seconds),
                    "local session runtime startup failed".to_string(),
                );
                Err(error)
            }
        }
    }

    #[allow(
        dead_code,
        reason = "compatibility callers and focused tests still use daemon-scoped launch defaults"
    )]
    fn compatibility_local_launch_context(&self, size: Size) -> Result<LocalSessionLaunchContext> {
        Ok(LocalSessionLaunchContext {
            current_directory: std::env::current_dir()?,
            shell: self.config.shell.clone(),
            size,
            config_layers: self.config.config_layers.clone(),
            environment: None,
        })
    }

    /// Resolves one live local session without creating a replacement.
    pub(crate) async fn resolve_local(
        &self,
        target: Option<&str>,
        requested_role: &str,
    ) -> Result<SessionRecord> {
        let _creation = self.creation_lock.lock().await;
        self.require_serving()?;
        match self.resolve_local_locked(target, requested_role) {
            Ok(record) => Ok(record),
            Err(error) if error.kind() == MezErrorKind::NotFound => {
                self.recover_local_locked(target).await
            }
            Err(error) => Err(error),
        }
    }

    fn resolve_local_locked(
        &self,
        target: Option<&str>,
        requested_role: &str,
    ) -> Result<SessionRecord> {
        self.require_serving()?;
        let _ = self.registry.prune_stale()?;
        let records = self.registry.list()?;
        let record = match target {
            Some(target) => resolve_session_record_target(&records, target),
            None if requested_role == "observer" => records.first(),
            None => records.iter().find(|record| record.accepts_primary),
        };
        record.cloned().ok_or_else(|| {
            MezError::new(
                MezErrorKind::NotFound,
                if target.is_some() {
                    "requested session was not found"
                } else {
                    "no attachable session is available"
                },
            )
        })
    }

    async fn recover_local_locked(&self, target: Option<&str>) -> Result<SessionRecord> {
        // Freeze the candidate list before recording failures, which advance
        // timestamps and would otherwise put the same broken default first.
        // Explicit selection always produces exactly one candidate.
        let candidates = self.recoverable_local_candidates(target)?;
        self.recover_local_candidates(candidates).await
    }

    async fn recover_local_candidates(
        &self,
        candidates: Vec<LocalSessionAssignment>,
    ) -> Result<SessionRecord> {
        let mut first_error = None;
        for assignment in candidates {
            self.require_serving()?;
            self.ensure_global_session_capacity().await?;
            match self.recover_local_assignment(assignment).await {
                Ok(record) => return Ok(record),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        Err(first_error.unwrap_or_else(|| {
            MezError::new(
                MezErrorKind::NotFound,
                "no recoverable local session is available",
            )
        }))
    }

    async fn recover_local_assignment(
        &self,
        assignment: LocalSessionAssignment,
    ) -> Result<SessionRecord> {
        let recovery = async {
            let checkpoint = assignment.checkpoint.as_ref().ok_or_else(|| {
                (
                    MezError::invalid_state(
                        "recoverable local session assignment has no checkpoint",
                    ),
                    RecoveryFailureDisposition::Terminal,
                )
            })?;
            let snapshots =
                local_checkpoint_repository(&self.config.config_root, &checkpoint.snapshot_id);
            let manifest = snapshots
                .inspect_async(&checkpoint.snapshot_id)
                .await
                .map_err(|error| recovery_artifact_failure(error.into()))?;
            if manifest.state.version != checkpoint.snapshot_version {
                return Err((
                    MezError::invalid_state(
                        "local session checkpoint manifest version does not match its assignment",
                    ),
                    RecoveryFailureDisposition::Terminal,
                ));
            }
            if manifest.state.session_id != assignment.session_id {
                return Err((
                    MezError::invalid_state(
                        "local session checkpoint is not restorable for its assignment",
                    ),
                    RecoveryFailureDisposition::Terminal,
                ));
            }
            let payload = snapshots
                .inspect_payload_async(&checkpoint.snapshot_id)
                .await
                .map_err(|error| recovery_artifact_failure(error.into()))?;
            // Schema 10 is not a portable restore. Build only the validated mux
            // topology here; the assigned factory must reopen the original root
            // and qualify private native bindings before starting any panes.
            let session = if payload
                .message_state
                .as_ref()
                .is_some_and(|s| s.schema_version == 10)
            {
                if !self.supervisor.local_custody_enabled() {
                    return Err((
                        MezError::invalid_state("original MMP custody recovery is not enabled"),
                        RecoveryFailureDisposition::Retryable,
                    ));
                }
                let input =
                    mez_snapshot_store::session_restore_input(&payload).map_err(|error| {
                        (MezError::from(error), RecoveryFailureDisposition::Terminal)
                    })?;
                input.validate_topology().map_err(|error| {
                    (MezError::from(error), RecoveryFailureDisposition::Terminal)
                })?;
                Session::from_restore_input(self.config.shell.clone(), input).map_err(|error| {
                    (MezError::from(error), RecoveryFailureDisposition::Terminal)
                })?
            } else {
                snapshots
                    .restore_session_from_payload_async(
                        &checkpoint.snapshot_id,
                        &payload,
                        self.config.shell.clone(),
                    )
                    .await
                    .map_err(|error| (error, RecoveryFailureDisposition::Terminal))?
                    .session
            };
            if session.id.to_string() != assignment.session_id {
                return Err((
                    MezError::invalid_state(
                        "restored local checkpoint produced a different session identity",
                    ),
                    RecoveryFailureDisposition::Terminal,
                ));
            }
            let (_, published) = self
                .start_prepared_session_with_layers(
                    session,
                    assignment.created_at_unix_seconds,
                    SessionRuntimeStartup::RestoredSnapshot {
                        payload: Box::new(payload),
                        restart_command: None,
                    },
                    self.config.config_layers.clone(),
                    Some(&assignment),
                )
                .await
                .map_err(|error| (error, RecoveryFailureDisposition::Retryable))?;
            published.ok_or_else(|| {
                (
                    MezError::invalid_state("restored session was not published"),
                    RecoveryFailureDisposition::Retryable,
                )
            })
        }
        .await;
        match recovery {
            Ok(record) => Ok(record),
            Err((error, disposition)) => {
                // Publication can already have activated and rolled back this
                // assignment. Never overwrite its diagnostic (or a successor's)
                // with a second failure against the old generation. The write
                // below still checks both generations under the repository lock.
                if !self
                    .local_assignments
                    .get(&assignment.session_id)?
                    .is_some_and(|current| {
                        current.boot_generation == assignment.boot_generation
                            && current.assignment_generation == assignment.assignment_generation
                    })
                {
                    return Err(error);
                }
                let now = follow_up_instant_unix_seconds(assignment.updated_at_unix_seconds);
                let persisted = match disposition {
                    RecoveryFailureDisposition::Retryable => {
                        self.local_assignments.record_retryable_recovery_failure(
                            &assignment.session_id,
                            assignment.boot_generation,
                            assignment.assignment_generation,
                            now,
                            local_recovery_failure("retryable", &error),
                        )
                    }
                    RecoveryFailureDisposition::Terminal => self.local_assignments.mark_failed(
                        &assignment.session_id,
                        assignment.boot_generation,
                        assignment.assignment_generation,
                        now,
                        local_recovery_failure("terminal", &error),
                    ),
                };
                match persisted {
                    Ok(_) => Err(error),
                    Err(fence_error) => Err(fence_error),
                }
            }
        }
    }

    fn recoverable_local_candidates(
        &self,
        target: Option<&str>,
    ) -> Result<Vec<LocalSessionAssignment>> {
        let mut assignments = self
            .local_assignments
            .list()?
            .into_iter()
            .filter(|assignment| assignment.state == LocalSessionAssignmentState::Recoverable)
            .collect::<Vec<_>>();
        match target {
            Some(target) => {
                let mut matches = assignments.into_iter().filter(|assignment| {
                    assignment.session_id == target || assignment.name == target
                });
                let assignment = matches.next().ok_or_else(|| {
                    MezError::new(
                        MezErrorKind::NotFound,
                        "recoverable local session was not found",
                    )
                })?;
                if matches.next().is_some() {
                    return Err(MezError::conflict(
                        "recoverable local session target is ambiguous",
                    ));
                }
                Ok(vec![assignment])
            }
            None => {
                assignments.sort_by(|left, right| {
                    right
                        .default_for_host
                        .cmp(&left.default_for_host)
                        .then_with(|| {
                            right
                                .updated_at_unix_seconds
                                .cmp(&left.updated_at_unix_seconds)
                        })
                        .then_with(|| left.session_id.cmp(&right.session_id))
                });
                Ok(assignments)
            }
        }
    }

    /// Reserves, starts, and activates one principal-owned remote session.
    #[allow(
        dead_code,
        reason = "non-routed callers retain the prepare-and-immediately-commit compatibility boundary"
    )]
    pub(crate) async fn create_remote(
        &self,
        principal: &RemotePrincipal,
        request: RemoteSessionCreateRequest,
    ) -> Result<RemoteSessionBinding> {
        self.prepare_remote(principal, request).await?.commit()
    }

    /// Reserves and starts one remote session while retaining Pending authority
    /// until the routed actor has accepted initialization.
    pub(crate) async fn prepare_remote(
        &self,
        principal: &RemotePrincipal,
        request: RemoteSessionCreateRequest,
    ) -> Result<RemoteSessionProvisioning> {
        let _creation = self.creation_lock.lock().await;
        self.require_serving()?;
        let now = current_unix_seconds()?;
        let _ = self.expire_due_leases_locked(now).await?;
        self.prepare_remote_locked(principal, request, now).await
    }

    /// Resolves the principal's deterministic default or transactionally
    /// prepares one new remote session when no attachable lease exists.
    pub(crate) async fn prepare_resolve_or_create_remote(
        &self,
        principal: &RemotePrincipal,
        request: RemoteSessionCreateRequest,
    ) -> Result<RemoteSessionProvisioning> {
        let _creation = self.creation_lock.lock().await;
        self.require_serving()?;
        let now = current_unix_seconds()?;
        let _ = self.expire_due_leases_locked(now).await?;
        if self.config.default_session_policy != HostDefaultSessionPolicy::None {
            let mut visible = self.visible_leases(principal)?;
            visible.sort_by(|left, right| {
                right
                    .default_for_owner
                    .cmp(&left.default_for_owner)
                    .then_with(|| {
                        right
                            .updated_at_unix_seconds
                            .cmp(&left.updated_at_unix_seconds)
                    })
                    .then_with(|| left.lease_id.cmp(&right.lease_id))
            });
            if let Some(lease) = visible
                .iter()
                .find(|lease| lease.state == RemoteSessionLeaseState::Active)
            {
                let runtime = self.supervisor.lookup(&lease.session_id)?;
                return Ok(RemoteSessionProvisioning::active(RemoteSessionBinding {
                    lease: lease.clone(),
                    runtime,
                }));
            }
            if let Some(lease) = visible
                .into_iter()
                .find(|lease| lease.state == RemoteSessionLeaseState::Pending)
            {
                return self
                    .resolve_replayed_create(lease)
                    .await
                    .map(RemoteSessionProvisioning::active);
            }
        }
        self.prepare_remote_locked(principal, request, now).await
    }

    async fn prepare_remote_locked(
        &self,
        principal: &RemotePrincipal,
        request: RemoteSessionCreateRequest,
        now: u64,
    ) -> Result<RemoteSessionProvisioning> {
        let authority = principal.host_routing;
        if !authority.session_create {
            return Err(MezError::forbidden(
                "remote principal is not permitted to create sessions",
            ));
        }
        if authority.max_active_leases == 0 || authority.max_live_sessions == 0 {
            return Err(MezError::forbidden(
                "remote principal has no session provisioning quota",
            ));
        }
        validate_session_name(request.name.as_deref())?;
        let prior_key = self.leases.list()?.iter().any(|lease| {
            lease.owner_principal_id == principal.trust_record_id
                && lease.idempotency_key == request.idempotency_key
        });
        if !prior_key {
            self.admit_remote_create(&principal.trust_record_id, REMOTE_CREATE_RATE_LIMIT)?;
        }
        let session_id = next_session_id()?;
        let lease_id = format!("lease-{}", session_id.trim_start_matches('$'));
        let fingerprint = creation_fingerprint(request.name.as_deref(), request.size);
        let reservation = self.leases.reserve_pending_with_limits(
            LeaseReservationRequest {
                lease_id,
                session_id: session_id.clone(),
                owner_principal_id: principal.trust_record_id.clone(),
                owner_live_session_limit: authority.max_live_sessions,
                name: request.name.clone(),
                default_for_owner: false,
                expires_at_unix_seconds: effective_lease_expiry(
                    now,
                    self.config.default_lease_lifetime_seconds,
                    authority.lease_lifetime_ceiling_seconds,
                ),
                idempotency_key: request.idempotency_key,
                creation_fingerprint: fingerprint,
                now_unix_seconds: now,
            },
            authority.max_active_leases,
            authority.max_live_sessions,
            self.config.max_sessions,
            self.config.max_live_sessions,
        )?;
        match reservation {
            LeaseReservation::Replay(lease) => self
                .resolve_replayed_create(lease)
                .await
                .map(RemoteSessionProvisioning::active),
            LeaseReservation::Created(lease) => {
                let mut provisioning = RemoteSessionProvisioning::pending(
                    self.leases.clone(),
                    self.supervisor.clone(),
                    self.authority_epoch.clone(),
                    lease.clone(),
                );
                self.ensure_global_session_capacity().await?;
                let started = self
                    .start_session(
                        lease.session_id.clone(),
                        lease.name.clone(),
                        request.size,
                        now,
                    )
                    .await;
                let runtime = match started {
                    Ok(runtime) => runtime,
                    Err(error) => return Err(error),
                };
                provisioning.set_runtime(runtime);
                Ok(provisioning)
            }
        }
    }

    /// Resolves an explicit target or deterministic default among active leases.
    pub(crate) async fn resolve_remote(
        &self,
        principal: &RemotePrincipal,
        target_json: Option<&str>,
    ) -> Result<RemoteSessionBinding> {
        let _creation = self.creation_lock.lock().await;
        self.require_serving()?;
        let _ = self
            .expire_due_leases_locked(current_unix_seconds()?)
            .await?;
        let mut visible = self.visible_leases(principal)?;
        visible.retain(|lease| lease.state == RemoteSessionLeaseState::Active);
        visible.sort_by(|left, right| {
            right
                .default_for_owner
                .cmp(&left.default_for_owner)
                .then_with(|| {
                    right
                        .updated_at_unix_seconds
                        .cmp(&left.updated_at_unix_seconds)
                })
                .then_with(|| left.lease_id.cmp(&right.lease_id))
        });
        let lease = match target_json {
            None if self.config.default_session_policy == HostDefaultSessionPolicy::None => None,
            None => visible.first(),
            Some(target_json) => {
                let target: serde_json::Value =
                    serde_json::from_str(target_json).map_err(|error| {
                        MezError::invalid_args(format!("remote session target is invalid: {error}"))
                    })?;
                let object = target.as_object().ok_or_else(|| {
                    MezError::invalid_args("remote session target must be an object")
                })?;
                visible.iter().find(|lease| {
                    object
                        .get("lease_id")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|value| value == lease.lease_id)
                        || object
                            .get("session_id")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|value| value == lease.session_id)
                        || object
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|value| lease.name.as_deref() == Some(value))
                })
            }
        }
        .cloned()
        .ok_or_else(|| MezError::new(MezErrorKind::NotFound, "remote session was not found"))?;
        let runtime = self.supervisor.lookup(&lease.session_id)?;
        Ok(RemoteSessionBinding { lease, runtime })
    }

    /// Lists only leases visible to a principal with explicit list authority.
    pub(crate) fn list_remote(
        &self,
        principal: &RemotePrincipal,
    ) -> Result<Vec<RemoteSessionLease>> {
        if !principal.host_routing.session_list {
            return Err(MezError::forbidden(
                "remote principal is not permitted to list sessions",
            ));
        }
        self.visible_leases(principal)
    }

    /// Force-terminates one visible remote session under an explicit
    /// destructive host-routing grant and durably revokes its lease first.
    pub(crate) async fn force_kill_remote(
        &self,
        principal: &RemotePrincipal,
        target: &str,
    ) -> Result<RemoteSessionLease> {
        if !principal.host_routing.session_kill
            || principal.role_ceiling != crate::security::remote::RemoteRoleCeiling::Primary
        {
            return Err(MezError::forbidden(
                "remote principal is not permitted to force-kill sessions",
            ));
        }
        if target.trim().is_empty() {
            return Err(MezError::invalid_args(
                "remote force-kill requires a lease id, session id, or exact name",
            ));
        }
        let _creation = self.creation_lock.lock().await;
        self.require_serving()?;
        let mut matches = self.visible_leases(principal)?.into_iter().filter(|lease| {
            lease.lease_id == target
                || lease.session_id == target
                || lease.name.as_deref() == Some(target)
        });
        let lease = matches
            .next()
            .ok_or_else(|| MezError::new(MezErrorKind::NotFound, "remote session was not found"))?;
        if matches.next().is_some() {
            return Err(MezError::conflict("remote session target is ambiguous"));
        }
        if lease.state == RemoteSessionLeaseState::Released {
            return Err(MezError::forbidden(
                "released remote session lease cannot be force-killed",
            ));
        }
        if lease.state == RemoteSessionLeaseState::Revoked {
            self.stop_terminal_lease_runtime_if_requested(&lease, true)
                .await?;
            return Ok(lease);
        }
        let revoked = self.leases.revoke(
            &lease.lease_id,
            lease.boot_generation,
            lease.lease_generation,
            follow_up_instant_unix_seconds(lease.updated_at_unix_seconds),
            Some("remote force-kill".to_string()),
        )?;
        self.notify_authority_change();
        self.stop_terminal_lease_runtime_if_requested(&revoked, true)
            .await?;
        Ok(revoked)
    }

    pub(crate) async fn snapshots(&self) -> Result<Vec<SessionSupervisorSnapshot>> {
        self.supervisor.snapshots().await
    }

    /// Lists recoverable hosted-local assignments that have no live socket
    /// after host restart but can be restored on explicit/default resolution.
    pub(crate) fn list_recoverable_local_assignments(&self) -> Result<Vec<LocalSessionAssignment>> {
        let mut assignments = self
            .local_assignments
            .list()?
            .into_iter()
            .filter(|assignment| assignment.state == LocalSessionAssignmentState::Recoverable)
            .collect::<Vec<_>>();
        assignments.sort_by(|left, right| {
            right
                .default_for_host
                .cmp(&left.default_for_host)
                .then_with(|| {
                    right
                        .updated_at_unix_seconds
                        .cmp(&left.updated_at_unix_seconds)
                })
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        Ok(assignments)
    }

    /// Holds the actual serialized admission lock for a controlled drain test.
    /// This grants no session, native cleanup or durable completion authority.
    #[cfg(test)]
    pub(crate) async fn hold_creation_for_tests(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.creation_lock.clone().lock_owned().await
    }

    #[cfg(test)]
    pub(crate) fn runtime_for_tests(&self, session_id: &str) -> Result<SessionRuntimeHandle> {
        self.supervisor.lookup(session_id)
    }

    /// Gives fixture-owned cleanup a fresh explicit relative budget. Production
    /// host teardown carries its already captured absolute deadline instead.
    #[cfg(test)]
    pub(crate) async fn shutdown_all(&self, force: bool, timeout: Duration) -> Result<()> {
        self.supervisor.shutdown_all(force, timeout).await
    }

    /// Finishes exact supervised shutdown within the caller's existing absolute
    /// deadline, preserving native attempts and completion-publication fences.
    pub(crate) async fn shutdown_all_until(
        &self,
        force: bool,
        deadline: tokio::time::Instant,
    ) -> Result<()> {
        self.supervisor.shutdown_all_until(force, deadline).await
    }

    /// Captures checkpoints for every active durable local assignment.
    pub(crate) async fn checkpoint_active_local_assignments(&self) -> Result<(usize, usize)> {
        let session_ids = self
            .local_assignments
            .list()?
            .into_iter()
            .filter(|assignment| assignment.state == LocalSessionAssignmentState::Active)
            .map(|assignment| assignment.session_id)
            .collect::<Vec<_>>();
        let mut checkpointed = 0usize;
        let mut failed = 0usize;
        for session_id in session_ids {
            match self.checkpoint_local_assignment(&session_id).await {
                Ok(_) => checkpointed = checkpointed.saturating_add(1),
                Err(_) => failed = failed.saturating_add(1),
            }
        }
        Ok((checkpointed, failed))
    }

    /// Requires fresh checkpoints for all active durable local assignments.
    pub(crate) async fn checkpoint_active_local_assignments_strict(&self) -> Result<usize> {
        let session_ids = self
            .local_assignments
            .list()?
            .into_iter()
            .filter(|assignment| assignment.state == LocalSessionAssignmentState::Active)
            .map(|assignment| assignment.session_id)
            .collect::<Vec<_>>();
        let mut checkpointed = 0usize;
        let mut failed = Vec::new();
        for session_id in session_ids {
            match self.checkpoint_local_assignment(&session_id).await {
                Ok(_) => checkpointed = checkpointed.saturating_add(1),
                Err(_) => failed.push(session_id),
            }
        }
        if failed.is_empty() {
            Ok(checkpointed)
        } else {
            Err(MezError::invalid_state(format!(
                "graceful host shutdown could not commit local checkpoints: {}",
                failed.join(", ")
            )))
        }
    }

    async fn checkpoint_local_assignment(
        &self,
        session_id: &str,
    ) -> Result<LocalSessionAssignment> {
        let creation = self.creation_lock.clone().lock_owned().await;
        let assignment = self
            .local_assignments
            .get(session_id)?
            .ok_or_else(|| MezError::new(MezErrorKind::NotFound, "local assignment not found"))?;
        if assignment.state != LocalSessionAssignmentState::Active {
            return Err(MezError::invalid_state(
                "only an active local assignment can be checkpointed",
            ));
        }
        let private = assignment
            .checkpoint
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.snapshot_id.starts_with("host-mmp-"));
        if !private {
            return self.publish_local_checkpoint(assignment, false).await;
        }
        // The actor's writer outlives the requesting future. Keep serialization
        // and assignment settlement with the issued operation, not its observer.
        let router = self.clone();
        tokio::spawn(async move {
            let _creation = creation;
            router.publish_local_checkpoint(assignment, true).await
        })
        .await
        .map_err(|error| {
            MezError::invalid_state(format!("local checkpoint task failed: {error}"))
        })?
    }

    /// Called under the creation lock. A generation fences assignment updates,
    /// but cannot identify a capture after an interrupted publication.
    async fn publish_local_checkpoint(
        &self,
        assignment: LocalSessionAssignment,
        private: bool,
    ) -> Result<LocalSessionAssignment> {
        let runtime = self.supervisor.lookup(&assignment.session_id)?;
        let prefix = if private {
            "host-mmp"
        } else {
            "local-checkpoint"
        };
        let mut snapshot_id = format!(
            "{prefix}-{}-{}-{}",
            assignment.session_id.trim_start_matches('$'),
            assignment.boot_generation,
            assignment.assignment_generation
        );
        if private {
            // A same-name manifest is idempotent in the snapshot repository,
            // even when its payload predates this actor capture. Never reuse it.
            snapshot_id.push_str(&format!("-{:032x}", rand::random::<u128>()));
        }
        let snapshots = local_checkpoint_repository(&self.config.config_root, &snapshot_id);
        // A recovered root may still be folding recipient retirement. Only a
        // refusal before issuance permits another capture, never a lost reply.
        let mut delays = [10, 20, 40, 80, 160, 320].into_iter();
        let snapshot = loop {
            match runtime
                .actor()
                .create_host_checkpoint(
                    snapshots.clone(),
                    snapshot_id.clone(),
                    Some(format!("local checkpoint {}", assignment.session_id)),
                )
                .await
            {
                Err(error)
                    if error.kind() == MezErrorKind::RateLimited
                        && error.message() == "MMP checkpoint not issued: custody lane busy" =>
                {
                    let Some(delay) = delays.next() else {
                        return Err(error);
                    };
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                result => break result?,
            }
        };
        let now = follow_up_instant_unix_seconds(assignment.updated_at_unix_seconds);
        let updated = self.local_assignments.update_checkpoint(
            &assignment.session_id,
            assignment.boot_generation,
            assignment.assignment_generation,
            LocalAssignmentCheckpoint {
                snapshot_id: snapshot.id.clone(),
                snapshot_version: snapshot.version,
                session_id: assignment.session_id.clone(),
                recorded_at_unix_seconds: now,
            },
            now,
        );
        match updated {
            Ok(updated) => {
                if let Some(prior) = assignment.checkpoint
                    && prior.snapshot_id != snapshot.id
                {
                    let _ =
                        local_checkpoint_repository(&self.config.config_root, &prior.snapshot_id)
                            .delete_async(&prior.snapshot_id)
                            .await;
                }
                Ok(updated)
            }
            Err(error) => {
                // A commit error alone cannot prove the candidate is unassigned.
                // Preserve both checkpoints if the authoritative read fails.
                if self
                    .local_assignments
                    .get(&assignment.session_id)
                    .is_ok_and(|current| {
                        current
                            .and_then(|value| value.checkpoint)
                            .is_none_or(|checkpoint| checkpoint.snapshot_id != snapshot.id)
                    })
                {
                    let _ = snapshots.delete_async(&snapshot.id).await;
                }
                Err(error)
            }
        }
    }

    /// Revokes due finite leases and stops any runtime that still backs them.
    pub(crate) async fn expire_due_leases(&self) -> Result<usize> {
        let _creation = self.creation_lock.lock().await;
        self.expire_due_leases_locked(current_unix_seconds()?).await
    }

    pub(crate) fn registry(&self) -> &SessionRegistry {
        &self.registry
    }

    async fn expire_due_leases_locked(&self, now_unix_seconds: u64) -> Result<usize> {
        let expired = self.leases.expire_due(now_unix_seconds)?;
        if !expired.is_empty() {
            self.notify_authority_change();
        }
        for lease in &expired {
            if self.supervisor.lookup(&lease.session_id).is_ok() {
                self.stop_or_track_terminal_runtime(&lease.session_id).await;
            }
        }
        Ok(expired.len())
    }

    /// Retries runtime teardown that could not complete after durable lease
    /// authority was already released, revoked, or expired.
    pub(crate) async fn reconcile_terminal_runtime_cleanup(&self) -> Result<usize> {
        let pending = self
            .terminal_runtime_cleanup
            .lock()
            .map_err(|_| MezError::invalid_state("terminal runtime cleanup lock was poisoned"))?
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let mut completed = 0usize;
        let mut failed = 0usize;
        for session_id in pending {
            match self.supervisor.stop(&session_id, true).await {
                Ok(()) => {
                    self.terminal_runtime_cleanup
                        .lock()
                        .map_err(|_| {
                            MezError::invalid_state("terminal runtime cleanup lock was poisoned")
                        })?
                        .remove(&session_id);
                    completed = completed.saturating_add(1);
                }
                Err(error) if error.kind() == MezErrorKind::NotFound => {
                    self.terminal_runtime_cleanup
                        .lock()
                        .map_err(|_| {
                            MezError::invalid_state("terminal runtime cleanup lock was poisoned")
                        })?
                        .remove(&session_id);
                    completed = completed.saturating_add(1);
                }
                Err(_) => failed = failed.saturating_add(1),
            }
        }
        if failed == 0 {
            Ok(completed)
        } else {
            Err(MezError::invalid_state(format!(
                "terminal runtime cleanup failed for {failed} sessions"
            )))
        }
    }

    async fn stop_or_track_terminal_runtime(&self, session_id: &str) {
        match self.supervisor.stop(session_id, true).await {
            Ok(()) => {}
            Err(error) if error.kind() == MezErrorKind::NotFound => {}
            Err(_) => {
                if let Ok(mut cleanup) = self.terminal_runtime_cleanup.lock() {
                    cleanup.insert(session_id.to_string());
                }
                self.notify_authority_change();
            }
        }
    }

    fn notify_authority_change(&self) {
        self.authority_epoch.send_modify(|epoch| {
            *epoch = epoch.saturating_add(1);
        });
    }

    fn admit_remote_create(&self, principal_id: &str, limit: usize) -> Result<()> {
        let now = Instant::now();
        let mut admission = self
            .create_admission
            .lock()
            .map_err(|_| MezError::invalid_state("remote create admission lock was poisoned"))?;
        admission.retain(|_, entry| {
            now.saturating_duration_since(entry.window_started) < REMOTE_CREATE_RATE_WINDOW
        });
        if !admission.contains_key(principal_id) && admission.len() >= MAX_TRACKED_CREATE_PRINCIPALS
        {
            return Err(MezError::rate_limited(
                "remote create admission tracking is at capacity",
            ));
        }
        let entry = admission
            .entry(principal_id.to_string())
            .or_insert(PrincipalCreateAdmission {
                window_started: now,
                attempts: 0,
            });
        if now.saturating_duration_since(entry.window_started) >= REMOTE_CREATE_RATE_WINDOW {
            entry.window_started = now;
            entry.attempts = 0;
        }
        if entry.attempts >= limit {
            return Err(MezError::rate_limited(
                "remote principal create rate limit has been reached",
            ));
        }
        entry.attempts = entry.attempts.saturating_add(1);
        Ok(())
    }

    /// Lists durable leases for local administration with optional filters.
    pub(crate) fn list_leases(
        &self,
        state: Option<RemoteSessionLeaseState>,
        owner: Option<&str>,
        include_terminal: bool,
    ) -> Result<Vec<RemoteSessionLease>> {
        let include_terminal =
            include_terminal || state.is_some_and(RemoteSessionLeaseState::is_garbage_collectable);
        Ok(self
            .leases
            .list()?
            .into_iter()
            .filter(|lease| state.is_none_or(|state| lease.state == state))
            .filter(|lease| owner.is_none_or(|owner| lease.owner_principal_id == owner))
            .filter(|lease| include_terminal || !lease.state.is_garbage_collectable())
            .collect())
    }

    /// Resolves one lease by lease id, session id, or exact name.
    pub(crate) fn get_lease(&self, target: &str) -> Result<RemoteSessionLease> {
        resolve_lease_target(self.leases.list()?, target)
    }

    /// Releases a durable reservation, requiring explicit termination when live.
    pub(crate) async fn release_lease(
        &self,
        target: &str,
        terminate: bool,
    ) -> Result<RemoteSessionLease> {
        let _creation = self.creation_lock.lock().await;
        let lease = self.get_lease(target)?;
        if lease.state == RemoteSessionLeaseState::Released {
            self.stop_terminal_lease_runtime_if_requested(&lease, terminate)
                .await?;
            return Ok(lease);
        }
        if lease.state == RemoteSessionLeaseState::Revoked {
            return Err(MezError::forbidden(
                "revoked remote session lease cannot be released",
            ));
        }
        require_active_lease_termination(&lease, terminate)?;
        let released = self.leases.release(
            &lease.lease_id,
            lease.boot_generation,
            lease.lease_generation,
            follow_up_instant_unix_seconds(lease.updated_at_unix_seconds),
        )?;
        self.notify_authority_change();
        self.stop_terminal_lease_runtime_if_requested(&released, terminate)
            .await?;
        Ok(released)
    }

    /// Revokes future attachment and recovery without revoking device trust.
    pub(crate) async fn revoke_lease(
        &self,
        target: &str,
        reason: Option<String>,
        terminate: bool,
    ) -> Result<RemoteSessionLease> {
        let _creation = self.creation_lock.lock().await;
        let lease = self.get_lease(target)?;
        if lease.state == RemoteSessionLeaseState::Revoked {
            self.stop_terminal_lease_runtime_if_requested(&lease, terminate)
                .await?;
            return Ok(lease);
        }
        if lease.state == RemoteSessionLeaseState::Released {
            return Err(MezError::forbidden(
                "released remote session lease cannot be revoked",
            ));
        }
        require_active_lease_termination(&lease, terminate)?;
        let revoked = self.leases.revoke(
            &lease.lease_id,
            lease.boot_generation,
            lease.lease_generation,
            follow_up_instant_unix_seconds(lease.updated_at_unix_seconds),
            reason,
        )?;
        self.notify_authority_change();
        self.stop_terminal_lease_runtime_if_requested(&revoked, terminate)
            .await?;
        Ok(revoked)
    }

    /// Previews or applies terminal lease garbage collection and checkpoint cleanup.
    pub(crate) async fn garbage_collect_leases(
        &self,
        policy: LeaseGarbageCollectionPolicy,
        apply: bool,
    ) -> Result<HostLeaseGarbageCollectionReport> {
        let _creation = self.creation_lock.lock().await;
        let preview = if apply {
            self.leases.apply_gc(policy)?
        } else {
            self.leases.preview_gc(policy)?
        };
        let cleanup = if apply {
            self.reconcile_snapshot_cleanup_locked().await?
        } else {
            HostSnapshotCleanupReport {
                deleted_snapshot_ids: Vec::new(),
                retained_snapshot_ids: Vec::new(),
                failed_deletions: 0,
            }
        };
        Ok(HostLeaseGarbageCollectionReport {
            preview,
            applied: apply,
            deleted_snapshot_ids: cleanup.deleted_snapshot_ids,
            retained_snapshot_ids: cleanup.retained_snapshot_ids,
        })
    }

    /// Retries durable snapshot cleanup intents without blocking unrelated
    /// host work when artifact deletion encounters a transient error.
    pub(crate) async fn reconcile_snapshot_cleanup(&self) -> Result<HostSnapshotCleanupReport> {
        let _creation = self.creation_lock.lock().await;
        self.reconcile_snapshot_cleanup_locked().await
    }

    async fn reconcile_snapshot_cleanup_locked(&self) -> Result<HostSnapshotCleanupReport> {
        let candidates = self.leases.snapshot_cleanup_candidates()?;
        let snapshots = SnapshotRepository::new(self.config.config_root.join("layouts"));
        let mut deleted_snapshot_ids = Vec::new();
        let mut retained_snapshot_ids = Vec::new();
        let mut failed_deletions = 0usize;
        for snapshot_id in candidates {
            if self.leases.snapshot_is_referenced(&snapshot_id)? {
                retained_snapshot_ids.push(snapshot_id);
                continue;
            }
            match snapshots.delete_async(&snapshot_id).await {
                Ok(_) if self.leases.acknowledge_snapshot_cleanup(&snapshot_id)? => {
                    deleted_snapshot_ids.push(snapshot_id);
                }
                Ok(_) => retained_snapshot_ids.push(snapshot_id),
                Err(_) => {
                    retained_snapshot_ids.push(snapshot_id);
                    failed_deletions = failed_deletions.saturating_add(1);
                }
            }
        }
        Ok(HostSnapshotCleanupReport {
            deleted_snapshot_ids,
            retained_snapshot_ids,
            failed_deletions,
        })
    }

    async fn stop_terminal_lease_runtime_if_requested(
        &self,
        lease: &RemoteSessionLease,
        terminate: bool,
    ) -> Result<()> {
        if !terminate {
            return Ok(());
        }
        match self.supervisor.stop(&lease.session_id, true).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == MezErrorKind::NotFound => Ok(()),
            Err(error) => {
                self.terminal_runtime_cleanup
                    .lock()
                    .map_err(|_| {
                        MezError::invalid_state("terminal runtime cleanup lock was poisoned")
                    })?
                    .insert(lease.session_id.clone());
                self.notify_authority_change();
                Err(error)
            }
        }
    }

    async fn resolve_replayed_create(
        &self,
        mut lease: RemoteSessionLease,
    ) -> Result<RemoteSessionBinding> {
        let deadline = tokio::time::Instant::now() + REMOTE_REPLAY_WAIT;
        loop {
            match lease.state {
                RemoteSessionLeaseState::Active => {
                    let runtime = self.supervisor.lookup(&lease.session_id)?;
                    return Ok(RemoteSessionBinding { lease, runtime });
                }
                RemoteSessionLeaseState::Pending if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    lease = self
                        .leases
                        .get(&lease.lease_id)?
                        .ok_or_else(|| MezError::invalid_state("replayed lease disappeared"))?;
                }
                RemoteSessionLeaseState::Failed => {
                    return Err(MezError::invalid_state(
                        lease
                            .failure
                            .unwrap_or_else(|| "remote session creation failed".to_string()),
                    ));
                }
                RemoteSessionLeaseState::Recoverable => {
                    return Err(MezError::invalid_state(
                        "remote session lease recovery is no longer supported",
                    ));
                }
                RemoteSessionLeaseState::Released | RemoteSessionLeaseState::Revoked => {
                    return Err(MezError::forbidden(
                        "remote session lease is no longer attachable",
                    ));
                }
                RemoteSessionLeaseState::Pending => {
                    return Err(MezError::invalid_state(
                        "remote session creation is still pending",
                    ));
                }
            }
        }
    }

    fn visible_leases(&self, principal: &RemotePrincipal) -> Result<Vec<RemoteSessionLease>> {
        let now = current_unix_seconds()?;
        let leases = self.leases.list()?;
        Ok(leases
            .into_iter()
            .filter(|lease| {
                lease
                    .expires_at_unix_seconds
                    .is_none_or(|expires_at| expires_at > now)
            })
            .filter(|lease| match principal.host_routing.session_attach_scope {
                RemoteSessionAttachScope::Own | RemoteSessionAttachScope::Shared => {
                    lease.owner_principal_id == principal.trust_record_id
                }
                RemoteSessionAttachScope::All => true,
            })
            .collect())
    }

    async fn ensure_global_session_capacity(&self) -> Result<()> {
        let _ = self.registry.prune_stale()?;
        if self.registry.list()?.len() >= self.config.max_sessions {
            return Err(MezError::conflict("host session limit has been reached"));
        }
        let live = self
            .supervisor
            .snapshots()
            .await?
            .into_iter()
            .filter(|snapshot| {
                matches!(
                    snapshot.state,
                    SessionSupervisorState::Starting
                        | SessionSupervisorState::Running
                        | SessionSupervisorState::Stopping
                )
            })
            .count();
        if live >= self.config.max_live_sessions {
            return Err(MezError::conflict(
                "host live session limit has been reached",
            ));
        }
        Ok(())
    }

    async fn start_session(
        &self,
        session_id: String,
        name: Option<String>,
        size: Size,
        created_at_unix_seconds: u64,
    ) -> Result<SessionRuntimeHandle> {
        validate_session_name(name.as_deref())?;
        let numeric_id = session_id
            .strip_prefix('$')
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| MezError::invalid_state("routed session id is invalid"))?;
        let mut session = Session::new_default(self.config.shell.clone(), size)?;
        session.id = SessionId::new('$', numeric_id);
        if let Some(name) = name {
            session.name = name;
        }
        self.start_prepared_session(
            session,
            created_at_unix_seconds,
            SessionRuntimeStartup::Initial {
                explicit_command: None,
                start_directory: None,
                environment: None,
            },
        )
        .await
    }

    async fn start_local_session(
        &self,
        assignment: &LocalSessionAssignment,
        name: Option<String>,
        context: LocalSessionLaunchContext,
        created_at_unix_seconds: u64,
    ) -> Result<(SessionRuntimeHandle, Option<SessionRecord>)> {
        validate_session_name(name.as_deref())?;
        let numeric_id = assignment
            .session_id
            .strip_prefix('$')
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| MezError::invalid_state("routed session id is invalid"))?;
        let mut session = Session::new_default(context.shell, context.size)?;
        session.id = SessionId::new('$', numeric_id);
        if let Some(name) = name {
            session.name = name;
        }
        self.start_prepared_session_with_layers(
            session,
            created_at_unix_seconds,
            SessionRuntimeStartup::Initial {
                explicit_command: None,
                start_directory: Some(context.current_directory),
                environment: context.environment,
            },
            context.config_layers,
            Some(assignment),
        )
        .await
    }

    async fn start_prepared_session(
        &self,
        session: Session,
        created_at_unix_seconds: u64,
        startup: SessionRuntimeStartup,
    ) -> Result<SessionRuntimeHandle> {
        self.start_prepared_session_with_layers(
            session,
            created_at_unix_seconds,
            startup,
            self.config.config_layers.clone(),
            None,
        )
        .await
        .map(|(handle, _)| handle)
    }

    async fn start_prepared_session_with_layers(
        &self,
        session: Session,
        created_at_unix_seconds: u64,
        startup: SessionRuntimeStartup,
        mut config_layers: Vec<ConfigLayer>,
        assignment: Option<&LocalSessionAssignment>,
    ) -> Result<(SessionRuntimeHandle, Option<SessionRecord>)> {
        let socket_path = hosted_session_socket_path(&self.config.runtime_root, &session.id)?;
        let event_path =
            auxiliary_socket_path_for_control_socket(&socket_path, AuxiliarySocketKind::Event)?;
        config_layers.push(ConfigLayer {
            name: "persistent-host-session-transport".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[transport.iroh]\nenabled = false\n".to_string(),
        });
        let request = SessionFactoryRequest {
            session,
            owner_uid: self.config.owner_uid,
            created_at_unix_seconds,
            config: SessionRuntimeConfig {
                layers: config_layers,
                root: self.config.config_root.clone(),
            },
            sockets: SessionSocketPublication {
                control_path: socket_path,
                publish_control: true,
                message_path: None,
                event_path: Some(event_path),
                publish_registry: true,
            },
            limits: SessionRuntimeLimits::default(),
            startup,
        };
        match assignment {
            Some(local) => {
                self.supervisor
                    .start_assigned(request, Some((&self.local_assignments, local)))
                    .await
            }
            None => self
                .supervisor
                .start(request)
                .await
                .map(|handle| (handle, None)),
        }
    }
}

/// Host-owned snapshots are not candidates for portable resume-latest.
/// Continue reading prior assignment references from the original repository.
fn local_checkpoint_repository(root: &std::path::Path, id: &str) -> SnapshotRepository {
    SnapshotRepository::new(root.join(if id.starts_with("host-mmp-") {
        "host-checkpoints"
    } else {
        "layouts"
    }))
}

fn local_recovery_failure(context: &str, error: &MezError) -> String {
    let mut failure = format!("local session recovery {context}: {}", error.message());
    if failure.len() > 1024 {
        failure.truncate(1024);
        while !failure.is_char_boundary(failure.len()) {
            failure.pop();
        }
    }
    failure
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryFailureDisposition {
    Retryable,
    Terminal,
}

fn recovery_artifact_failure(error: MezError) -> (MezError, RecoveryFailureDisposition) {
    let disposition = match error.kind() {
        MezErrorKind::Io | MezErrorKind::Conflict | MezErrorKind::RateLimited => {
            RecoveryFailureDisposition::Retryable
        }
        _ => RecoveryFailureDisposition::Terminal,
    };
    (error, disposition)
}

fn reconcile_runtime_completion(
    leases: &RemoteSessionLeaseRepository,
    local_assignments: &LocalSessionAssignmentRepository,
    completion: &SessionSupervisorSnapshot,
) -> Result<()> {
    let diagnostic = completion
        .failure
        .clone()
        .unwrap_or_else(|| match completion.runtime_state {
            Some(state) => format!("supervised runtime completed in state {state:?}"),
            None => "supervised runtime completed without a lifecycle state".to_string(),
        });
    if let Some(lease) = leases.get_by_session(&completion.session_id)? {
        if lease.state == RemoteSessionLeaseState::Active {
            reconcile_active_lease_after_runtime_exit(leases, lease, diagnostic)?;
        }
        return Ok(());
    }
    let Some(assignment) = local_assignments.get(&completion.session_id)? else {
        return Ok(());
    };
    if assignment.state != LocalSessionAssignmentState::Active {
        return Ok(());
    }
    let now = follow_up_instant_unix_seconds(assignment.updated_at_unix_seconds);
    if completion.explicitly_killed {
        local_assignments.mark_failed(
            &assignment.session_id,
            assignment.boot_generation,
            assignment.assignment_generation,
            now,
            format!("local runtime was explicitly killed: {diagnostic}"),
        )?;
    } else if assignment.checkpoint.is_some() {
        local_assignments.mark_recoverable_after_runtime_exit(
            &assignment.session_id,
            assignment.boot_generation,
            assignment.assignment_generation,
            now,
            diagnostic,
        )?;
    } else {
        local_assignments.mark_failed(
            &assignment.session_id,
            assignment.boot_generation,
            assignment.assignment_generation,
            now,
            format!("local runtime completed without a committed checkpoint: {diagnostic}"),
        )?;
    }
    Ok(())
}

fn reconcile_active_lease_after_runtime_exit(
    leases: &RemoteSessionLeaseRepository,
    lease: RemoteSessionLease,
    diagnostic: String,
) -> Result<()> {
    let now = follow_up_instant_unix_seconds(lease.updated_at_unix_seconds);
    leases.mark_failed(
        &lease.lease_id,
        lease.boot_generation,
        lease.lease_generation,
        now,
        format!("supervised remote runtime completed; recovery is unsupported: {diagnostic}"),
    )?;
    Ok(())
}

fn require_active_lease_termination(lease: &RemoteSessionLease, terminate: bool) -> Result<()> {
    if lease.state == RemoteSessionLeaseState::Active && !terminate {
        return Err(MezError::conflict(
            "active remote session lease requires explicit termination",
        ));
    }
    Ok(())
}

fn resolve_lease_target(
    leases: Vec<RemoteSessionLease>,
    target: &str,
) -> Result<RemoteSessionLease> {
    if target.trim().is_empty() {
        return Err(MezError::invalid_args(
            "remote session lease target is required",
        ));
    }
    let mut matches = leases.into_iter().filter(|lease| {
        lease.lease_id == target
            || lease.session_id == target
            || lease.name.as_deref() == Some(target)
    });
    let lease = matches.next().ok_or_else(|| {
        MezError::new(MezErrorKind::NotFound, "remote session lease was not found")
    })?;
    if matches.next().is_some() {
        return Err(MezError::conflict(
            "remote session lease target is ambiguous",
        ));
    }
    Ok(lease)
}

fn validate_session_name(name: Option<&str>) -> Result<()> {
    if name.is_some_and(|name| {
        name.trim().is_empty() || name.len() > 256 || name.chars().any(char::is_control)
    }) {
        return Err(MezError::invalid_args(
            "session name must be printable text up to 256 bytes",
        ));
    }
    Ok(())
}

fn validate_local_launch_context(context: &LocalSessionLaunchContext) -> Result<()> {
    let metadata = std::fs::metadata(&context.current_directory)?;
    if !context.current_directory.is_absolute() || !metadata.is_dir() {
        return Err(MezError::invalid_args(
            "local session launch directory must be an absolute accessible directory",
        ));
    }
    if !context.shell.path().is_absolute() || !context.shell.path().is_file() {
        return Err(MezError::invalid_args(
            "local session shell must be an absolute executable file",
        ));
    }
    if context.config_layers.is_empty() || context.config_layers.len() > 32 {
        return Err(MezError::invalid_args(
            "local session launch context must contain between 1 and 32 config layers",
        ));
    }
    let config_bytes = context
        .config_layers
        .iter()
        .try_fold(0usize, |total, layer| total.checked_add(layer.text.len()))
        .ok_or_else(|| MezError::invalid_args("local session config layers are too large"))?;
    if config_bytes > 512 * 1024 {
        return Err(MezError::invalid_args(
            "local session config layers exceed the bounded request size",
        ));
    }
    if let Some(environment) = &context.environment
        && (environment.len() > 16
            || environment.iter().any(|(key, value)| {
                !local_launch_environment_key_allowed(key)
                    || value.len() > 4096
                    || value.contains('\0')
            }))
    {
        return Err(MezError::invalid_args(
            "local session environment contains an unsupported or oversized value",
        ));
    }
    Ok(())
}

pub(crate) fn local_launch_environment_key_allowed(key: &str) -> bool {
    matches!(
        key,
        "HOME"
            | "PATH"
            | "USER"
            | "LOGNAME"
            | "SHELL"
            | "COLUMNS"
            | "LINES"
            | "LANG"
            | "LC_ALL"
            | "LC_CTYPE"
            | "COLORTERM"
            | "TERM_PROGRAM"
            | "TERM_PROGRAM_VERSION"
            | "TERM_FEATURES"
            | "NO_COLOR"
    )
}

fn creation_fingerprint(name: Option<&str>, size: Size) -> String {
    let mut digest = Sha256::new();
    digest.update(b"mezzanine-remote-session-create-v1\0");
    digest.update(name.unwrap_or_default().as_bytes());
    digest.update(b"\0");
    digest.update(size.columns.to_le_bytes());
    digest.update(size.rows.to_le_bytes());
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn effective_lease_expiry(
    now_unix_seconds: u64,
    configured_lifetime_seconds: u64,
    principal_ceiling_seconds: Option<u64>,
) -> Option<u64> {
    let configured = (configured_lifetime_seconds > 0).then_some(configured_lifetime_seconds);
    let ceiling = principal_ceiling_seconds.filter(|seconds| *seconds > 0);
    let lifetime = match (configured, ceiling) {
        (Some(configured), Some(ceiling)) => Some(configured.min(ceiling)),
        (Some(configured), None) => Some(configured),
        (None, Some(ceiling)) => Some(ceiling),
        (None, None) => None,
    }?;
    Some(now_unix_seconds.saturating_add(lifetime))
}

fn next_session_id() -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| MezError::invalid_state("system clock is before the Unix epoch"))?;
    let counter = NEXT_ROUTED_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let value = now
        .as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(now.subsec_nanos()))
        ^ (u64::from(std::process::id()) << 32)
        ^ counter;
    Ok(SessionId::new('$', value.max(1)).to_string())
}

fn current_unix_seconds() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| MezError::invalid_state("system clock is before the Unix epoch"))
}

/// Returns the instant for a lease or assignment write that follows an earlier
/// write to the same record.
///
/// Wall-clock unix seconds truncate and can step backward, so a follow-up write
/// sampled after the record's stored write can still name an earlier second.
/// Deriving the instant from the record's own `updated_at_unix_seconds` keeps
/// the write non-stale by construction while preserving same-second terminal
/// transitions for immediate lease garbage-collection previews.
fn follow_up_instant_unix_seconds(record_updated_at_unix_seconds: u64) -> u64 {
    current_unix_seconds()
        .unwrap_or(record_updated_at_unix_seconds)
        .max(record_updated_at_unix_seconds)
}

#[cfg(test)]
pub(super) mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::*;
    use crate::config::{ConfigFormat, ConfigScope};
    use crate::control::RequestedRole;
    use crate::host::shell::{ResolvedShell, ShellSource};
    use crate::security::remote::{
        RemoteHostRoutingAuthority, RemoteRoleCeiling, RemoteSessionAttachScope,
    };

    /// Verifies follow-up lease writes retain a persisted timestamp when the
    /// wall-clock sample cannot advance it, preserving repository fencing.
    #[test]
    fn follow_up_instant_never_precedes_persisted_timestamp() {
        let persisted = u64::MAX;
        assert_eq!(follow_up_instant_unix_seconds(persisted), persisted);
    }

    /// Prepared remote authority remains non-routable until explicit commit.
    #[tokio::test(flavor = "current_thread")]
    async fn remote_provisioning_activates_only_after_commit() {
        let root = test_root("provisioning-commit");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("provisioning-owner", 2);
        let prepared = router
            .prepare_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("prepared".to_string()),
                    idempotency_key: "prepared-create".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();
        let session_id = prepared.lease().session_id.clone();
        assert_eq!(prepared.lease().state, RemoteSessionLeaseState::Pending);
        assert_eq!(
            router.get_lease(&prepared.lease().lease_id).unwrap().state,
            RemoteSessionLeaseState::Pending
        );
        let unresolved = router
            .resolve_remote(
                &principal,
                Some(&serde_json::json!({"session_id":session_id}).to_string()),
            )
            .await
            .unwrap_err();
        assert_eq!(unresolved.kind(), MezErrorKind::NotFound);

        let committed = prepared.commit().unwrap();
        assert_eq!(committed.lease.state, RemoteSessionLeaseState::Active);
        assert_eq!(
            router
                .resolve_remote(
                    &principal,
                    Some(&serde_json::json!({"session_id":session_id}).to_string()),
                )
                .await
                .unwrap()
                .lease
                .lease_id,
            committed.lease.lease_id
        );
        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Bare remote attach must provision the first authorized session, then
    /// resolve that retained lease on a later client process even when the
    /// fallback idempotency key changes. This prevents reconnect from silently
    /// substituting a new blank session.
    #[tokio::test(flavor = "current_thread")]
    async fn remote_resolve_or_create_reuses_retained_session_across_client_keys() {
        let root = test_root("remote-resolve-or-create");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("resolve-or-create-owner", 2);
        let first = router
            .prepare_resolve_or_create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: None,
                    idempotency_key: "first-client-process".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap()
            .commit()
            .unwrap();
        let selected = router
            .prepare_resolve_or_create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: None,
                    idempotency_key: "later-client-process".to_string(),
                    size: Size::new(120, 40).unwrap(),
                },
            )
            .await
            .unwrap()
            .commit()
            .unwrap();

        assert_eq!(selected.lease.lease_id, first.lease.lease_id);
        assert_eq!(selected.lease.session_id, first.lease.session_id);
        assert_eq!(router.leases.list().unwrap().len(), 1);
        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Dropping an uncommitted provisioning transaction terminalizes its
    /// pending lease and cancels the allocated runtime without duplication.
    #[tokio::test(flavor = "current_thread")]
    async fn dropped_remote_provisioning_fails_lease_and_stops_runtime() {
        let root = test_root("provisioning-drop");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("drop-owner", 2);
        let request = RemoteSessionCreateRequest {
            name: Some("drop-before-commit".to_string()),
            idempotency_key: "drop-before-commit".to_string(),
            size: Size::new(80, 24).unwrap(),
        };
        let prepared = router
            .prepare_remote(&principal, request.clone())
            .await
            .unwrap();
        let lease_id = prepared.lease().lease_id.clone();
        let session_id = prepared.lease().session_id.clone();
        assert!(router.supervisor.lookup(&session_id).is_ok());
        drop(prepared);

        assert_eq!(
            router.get_lease(&lease_id).unwrap().state,
            RemoteSessionLeaseState::Failed
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while router.supervisor.lookup(&session_id).is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let replay = router.create_remote(&principal, request).await.unwrap_err();
        assert_eq!(replay.kind(), MezErrorKind::InvalidState);
        assert_eq!(
            router
                .leases
                .list()
                .unwrap()
                .iter()
                .filter(|lease| lease.idempotency_key == "drop-before-commit")
                .count(),
            1
        );
        let _ = fs::remove_dir_all(root);
    }

    /// Runtime completion fails the matching durable remote lease after the
    /// supervisor accepts that exact generation; remote recovery is unsupported.
    #[tokio::test(flavor = "current_thread")]
    async fn supervised_runtime_exit_reconciles_active_durable_leases() {
        let root = test_root("runtime-exit-lease");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("exit-owner", 2);
        let checkpointed = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("checkpointed-exit".to_string()),
                    idempotency_key: "checkpointed-exit".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();
        let uncheckpointed = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("uncheckpointed-exit".to_string()),
                    idempotency_key: "uncheckpointed-exit".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();

        checkpointed
            .runtime
            .force_shutdown("test checkpointed runtime exit".to_string())
            .await
            .unwrap();
        uncheckpointed
            .runtime
            .force_shutdown("test uncheckpointed runtime exit".to_string())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if router
                    .supervisor
                    .lookup(&checkpointed.lease.session_id)
                    .is_err()
                    && router
                        .supervisor
                        .lookup(&uncheckpointed.lease.session_id)
                        .is_err()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let failed_checkpointed = router.get_lease(&checkpointed.lease.lease_id).unwrap();
        assert_eq!(failed_checkpointed.state, RemoteSessionLeaseState::Failed);
        assert!(failed_checkpointed.checkpoint.is_none());
        let failed = router.get_lease(&uncheckpointed.lease.lease_id).unwrap();
        assert_eq!(failed.state, RemoteSessionLeaseState::Failed);
        assert!(
            failed
                .failure
                .as_deref()
                .is_some_and(|failure| failure.contains("runtime completed"))
        );

        let _ = fs::remove_dir_all(root);
    }

    /// Concurrent bare-CLI resolution must select or create one shared local
    /// session atomically, while explicit fresh creation remains non-deduplicated.
    #[tokio::test(flavor = "current_thread")]
    async fn local_resolve_or_create_is_atomic_while_create_remains_fresh() {
        let root = test_root("local-roc");
        let router = HostSessionRouter::new(test_config(&root));
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let router = router.clone();
            requests.spawn(async move {
                router
                    .resolve_or_create_local(Size::new(80, 24).unwrap())
                    .await
            });
        }

        let mut selected_session_ids = Vec::new();
        while let Some(result) = requests.join_next().await {
            selected_session_ids.push(result.unwrap().unwrap().session_id);
        }
        assert_eq!(selected_session_ids.len(), 8);
        assert!(
            selected_session_ids
                .iter()
                .all(|session_id| session_id == &selected_session_ids[0])
        );
        assert_eq!(router.registry().list().unwrap().len(), 1);

        let first_fresh = router
            .create_local(Some("fresh-one".to_string()), Size::new(80, 24).unwrap())
            .await
            .unwrap();
        let second_fresh = router
            .create_local(Some("fresh-two".to_string()), Size::new(80, 24).unwrap())
            .await
            .unwrap();
        assert_ne!(first_fresh.session_id, second_fresh.session_id);
        assert_eq!(router.registry().list().unwrap().len(), 3);

        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// A local create derives its reservation and activation from one captured
    /// instant, so a wall-clock second boundary cannot leave the stored update
    /// time ahead of the creation time it completes.
    #[tokio::test(flavor = "current_thread")]
    async fn local_create_activates_with_the_reservation_instant() {
        let root = test_root("local-single-instant");
        let router = HostSessionRouter::new(test_config(&root));
        let record = router
            .create_local(
                Some("local-single-instant".to_string()),
                Size::new(80, 24).unwrap(),
            )
            .await
            .unwrap();
        let assignment = router
            .local_assignments
            .get(&record.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            assignment.updated_at_unix_seconds,
            assignment.created_at_unix_seconds
        );

        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Startup imports legacy remote lease rows, fails them, and deletes their
    /// obsolete checkpoint snapshots without affecting local recovery.
    #[tokio::test(flavor = "current_thread")]
    async fn startup_retires_legacy_remote_checkpoint_artifacts() {
        let root = test_root("legacy-remote-cleanup");
        let config = test_config(&root);
        let session_id = "$991817";
        let snapshot_id = "legacy-remote-snapshot";
        let mut session =
            Session::new_default(config.shell.clone(), Size::new(80, 24).unwrap()).unwrap();
        session.id = SessionId::parse('$', session_id.to_string()).unwrap();
        SnapshotRepository::new(config.config_root.join("layouts"))
            .create_from_session(snapshot_id, None, &session)
            .unwrap();

        let lease_directory = config.config_root.join("host").join("leases");
        fs::create_dir_all(&lease_directory).unwrap();
        fs::set_permissions(&lease_directory, fs::Permissions::from_mode(0o700)).unwrap();
        let legacy_store = serde_json::json!({
            "version": 1,
            "boot_generation": 0,
            "leases": [{
                "lease_id": "legacy-remote-lease",
                "session_id": session_id,
                "owner_principal_id": "legacy-owner",
                "owner_live_session_limit": 1,
                "name": null,
                "default_for_owner": false,
                "state": "recoverable",
                "created_at_unix_seconds": 10,
                "updated_at_unix_seconds": 12,
                "activated_at_unix_seconds": 11,
                "terminal_at_unix_seconds": null,
                "expires_at_unix_seconds": null,
                "idempotency_key": "legacy-create",
                "creation_fingerprint": "legacy-fingerprint",
                "checkpoint": {
                    "snapshot_id": snapshot_id,
                    "snapshot_version": 1,
                    "session_id": session_id,
                    "recorded_at_unix_seconds": 12
                },
                "failure": null,
                "boot_generation": 0,
                "lease_generation": 2
            }],
            "snapshot_cleanup_candidates": []
        });
        let legacy_path = lease_directory.join("leases.json");
        fs::write(&legacy_path, serde_json::to_vec(&legacy_store).unwrap()).unwrap();
        fs::set_permissions(&legacy_path, fs::Permissions::from_mode(0o600)).unwrap();

        let router = HostSessionRouter::new(config.clone());
        let reconciliation = router.reconcile_startup().unwrap();
        assert_eq!(reconciliation.failed, 1);
        assert_eq!(reconciliation.snapshot_cleanup_pending, 1);
        let lease = router.get_lease("legacy-remote-lease").unwrap();
        assert_eq!(lease.state, RemoteSessionLeaseState::Failed);
        assert!(lease.checkpoint.is_none());

        let cleanup = router.reconcile_snapshot_cleanup().await.unwrap();
        assert_eq!(cleanup.deleted_snapshot_ids, vec![snapshot_id]);
        assert!(cleanup.retained_snapshot_ids.is_empty());
        assert_eq!(router.reconcile().unwrap().snapshot_cleanup_pending, 0);
        assert!(
            SnapshotRepository::new(config.config_root.join("layouts"))
                .inspect(snapshot_id)
                .is_err()
        );
        let _ = fs::remove_dir_all(root);
    }

    pub(in crate::host) fn offline_custody_router(
        config: HostSessionRouterConfig,
    ) -> HostSessionRouter {
        let mut router = HostSessionRouter::new(config);
        router.supervisor.qualify_local_custody_for_tests();
        router
    }

    /// Simulate a lost refresh observer after payload or manifest publication
    /// but before the router advances the assignment. Neither artifact proves
    /// that the next capture was published, even with matching session/name.
    async fn interrupted_private_refresh(manifest: bool) {
        let root = test_root(if manifest {
            "lost-manifest-reply"
        } else {
            "lost-payload-reply"
        });
        let config = test_config(&root);
        let router = offline_custody_router(config.clone());
        let created = router
            .create_local(None, Size::new(80, 24).unwrap())
            .await
            .unwrap();
        let id = &created.session_id;
        let assignment = router.local_assignments.get(id).unwrap().unwrap();
        let prior = assignment.checkpoint.unwrap();
        let snapshots = local_checkpoint_repository(&config.config_root, &prior.snapshot_id);
        let original = snapshots
            .inspect_payload_async(&prior.snapshot_id)
            .await
            .unwrap();
        let interrupted = format!(
            "host-mmp-{}-{}-{}",
            id.trim_start_matches('$'),
            assignment.boot_generation,
            assignment.assignment_generation
        );
        assert_ne!(interrupted, prior.snapshot_id);
        if manifest {
            snapshots
                .publish_async(
                    &interrupted,
                    Some(format!("local checkpoint {id}")),
                    id,
                    || original,
                )
                .await
                .unwrap();
        } else {
            snapshots
                .write_payload_async(&interrupted, &original)
                .await
                .unwrap();
        }
        let refreshed = router.checkpoint_local_assignment(id).await;
        router
            .shutdown_all(true, Duration::from_secs(3))
            .await
            .unwrap();
        let evidence = refreshed.as_ref().ok().map(|next| {
            let checkpoint = next.checkpoint.as_ref().unwrap();
            assert_eq!(
                next.assignment_generation,
                assignment.assignment_generation + 1
            );
            let payload = snapshots.inspect_payload(&checkpoint.snapshot_id).unwrap();
            assert_eq!(payload.session_id, *id);
            assert_eq!(payload.message_state.unwrap().schema_version, 10);
            checkpoint.snapshot_id.clone()
        });
        fs::remove_dir_all(root).unwrap();
        refreshed.unwrap();
        assert_ne!(evidence.as_deref(), Some(interrupted.as_str()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hosted_local_interrupted_payload_does_not_block_refresh() {
        interrupted_private_refresh(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hosted_local_interrupted_manifest_is_not_a_fresh_capture() {
        interrupted_private_refresh(true).await;
    }

    /// On this executor the spawned owner cannot run until the first poll
    /// yields. Drop only the observer before allowing the owner to proceed.
    #[tokio::test(flavor = "current_thread")]
    async fn hosted_local_cancelled_refresh_keeps_assignment_serialized() {
        let root = test_root("cancelled-private-refresh");
        let config = test_config(&root);
        let router = offline_custody_router(config.clone());
        let created = router
            .create_local(None, Size::new(80, 24).unwrap())
            .await
            .unwrap();
        let id = &created.session_id;
        let initial = router.local_assignments.get(id).unwrap().unwrap();
        tokio::select! {
            biased;
            result = router.checkpoint_local_assignment(id) => panic!("unexpected inline refresh: {result:?}"),
            () = std::future::ready(()) => {}
        }
        assert!(router.creation_lock.try_lock().is_err());
        let next = router.checkpoint_local_assignment(id).await.unwrap();
        assert_eq!(
            next.assignment_generation,
            initial.assignment_generation + 2
        );
        let checkpoint = next.checkpoint.unwrap();
        let snapshots = local_checkpoint_repository(&config.config_root, &checkpoint.snapshot_id);
        let payload = snapshots
            .inspect_payload_async(&checkpoint.snapshot_id)
            .await
            .unwrap();
        assert_eq!(payload.session_id, *id);
        assert_eq!(payload.message_state.unwrap().schema_version, 10);
        router
            .shutdown_all(true, Duration::from_secs(3))
            .await
            .unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// Fail the actual upsert after the supervisor has taken the generation.
    /// Recovery must retain the checkpoint and report discovery, not a stale
    /// write from a second attempt to mark the old generation retryable.
    #[tokio::test(flavor = "current_thread")]
    async fn hosted_local_discovery_failure_retains_original_for_retry() {
        let root = test_root("local-discovery");
        let config = test_config(&root);
        let initial = HostSessionRouter::new(config.clone());
        let created = initial
            .create_local(None, Size::new(80, 24).unwrap())
            .await
            .unwrap();
        let id = &created.session_id;
        assert!(!crate::host::session::custody_root_for_tests(&config.config_root, id).exists());
        let checkpoint = initial
            .checkpoint_local_assignment(id)
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        assert!(checkpoint.snapshot_id.starts_with("local-checkpoint-"));
        initial
            .shutdown_all(true, Duration::from_secs(3))
            .await
            .unwrap();
        drop(initial);

        let database = config.runtime_root.join("sessions.sqlite");
        let saved = root.join("registry-before-fault");
        let restarted = HostSessionRouter::new(config);
        restarted.reconcile_startup().unwrap();
        let original = restarted.local_assignments.get(id).unwrap().unwrap();
        fs::rename(&database, &saved).unwrap();
        fs::create_dir(&database).unwrap();
        let error = restarted
            .recover_local_assignment(original.clone())
            .await
            .unwrap_err();
        fs::remove_dir(&database).unwrap();
        fs::rename(&saved, &database).unwrap();
        let retained = restarted.local_assignments.get(id).unwrap().unwrap();
        assert_eq!(retained.state, LocalSessionAssignmentState::Recoverable);
        assert_eq!(
            retained.assignment_generation,
            original.assignment_generation + 2
        );
        assert_eq!(retained.checkpoint.as_ref(), Some(&checkpoint));
        assert!(restarted.registry.list().unwrap().is_empty());
        assert!(!created.socket_path.exists());
        assert!(!restarted.supervisor.contains(id).unwrap());
        let recovered = restarted.resolve_local(Some(id), "primary").await.unwrap();
        restarted
            .shutdown_all(true, Duration::from_secs(3))
            .await
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(recovered.session_id, *id);
        assert!(error.message().contains("discovery"), "{error}");
    }

    /// One unavailable original must not repeatedly win default selection.
    /// Explicit selection must never substitute another session.
    #[tokio::test(flavor = "current_thread")]
    async fn hosted_local_broken_default_does_not_mask_healthy_original() {
        let root = test_root("local-isolation");
        let config = test_config(&root);
        let initial = offline_custody_router(config.clone());
        let size = Size::new(80, 24).unwrap();
        let healthy = initial
            .create_local(Some("healthy".into()), size)
            .await
            .unwrap();
        let broken = initial
            .create_local(Some("broken".into()), size)
            .await
            .unwrap();
        initial
            .shutdown_all(true, Duration::from_secs(3))
            .await
            .unwrap();
        drop(initial);
        let absent =
            crate::host::session::custody_root_for_tests(&config.config_root, &broken.session_id);
        fs::rename(&absent, root.join("withheld-original")).unwrap();
        let restarted = offline_custody_router(config);
        restarted.reconcile_startup().unwrap();
        assert!(
            restarted
                .resolve_local(Some(&broken.session_id), "primary")
                .await
                .is_err()
        );
        assert!(!absent.exists());
        assert!(restarted.registry.list().unwrap().is_empty());
        let recovered = restarted.resolve_local(None, "primary").await;
        restarted
            .shutdown_all(true, Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(recovered.unwrap().session_id, healthy.session_id);
        fs::remove_dir_all(root).unwrap();
    }

    /// A checkpointed hosted-local assignment survives host restart as
    /// recoverable metadata and lazily restores the same stable session ID.
    #[tokio::test(flavor = "current_thread")]
    async fn hosted_local_assignment_restores_same_identity_after_restart() {
        let root = test_root("local-restart-recovery");
        let config = test_config(&root);
        let initial = offline_custody_router(config.clone());
        let created = initial
            .create_local(
                Some("durable-local".to_string()),
                Size::new(91, 33).unwrap(),
            )
            .await
            .unwrap();
        // No periodic checkpoint or unrelated request may be needed to recover
        // a newly published local assignment's original message store.
        let assignment = initial
            .local_assignments
            .get(&created.session_id)
            .unwrap()
            .unwrap();
        let first = assignment.checkpoint.expect("first hosted checkpoint");
        assert!(
            SnapshotRepository::new(config.config_root.join("layouts"))
                .latest(None)
                .unwrap()
                .is_none()
        );
        let snapshots = local_checkpoint_repository(&config.config_root, &first.snapshot_id);
        let payload = snapshots
            .inspect_payload_async(&first.snapshot_id)
            .await
            .unwrap();
        let first_state = payload.message_state.unwrap();
        assert_eq!(first_state.schema_version, 10);
        // Hosted sessions expose no raw socket. Exercise the actor's framed
        // ingress directly; the new registration must not survive restart.
        use crate::protocol::message::{decode_mmp_frame, encode_mmp_body};
        let runtime = initial.supervisor.lookup(&created.session_id).unwrap();
        let hello = || {
            runtime.actor().handle_message_input(
                encode_mmp_body(r#"{"protocol":"mmp/1","type":"hello","role":"host-test"}"#),
                4096,
                Default::default(),
                10,
            )
        };
        let sender = hello().await.unwrap().connection;
        let target = hello().await.unwrap().connection;
        let input = encode_mmp_body(
            &serde_json::json!({
                "protocol":"mmp/1", "type":"send", "id":"post-checkpoint", "time":"original",
                "scope":"session", "sender":{"agent_id":sender.agent_id.as_ref().unwrap().as_str()},
                "recipient":{"agent_id":target.agent_id.as_ref().unwrap().as_str()},
                "content_type":"text/plain; charset=utf-8", "payload":"after checkpoint",
                "ttl_ms":null, "correlation_id":null
            })
            .to_string(),
        );
        let reply = runtime
            .actor()
            .handle_message_input(input, 4096, sender, 20)
            .await
            .unwrap();
        let ack: serde_json::Value =
            serde_json::from_str(&decode_mmp_frame(&reply.output, 4096).unwrap().0).unwrap();
        assert_eq!(ack["type"], "ack", "{ack}");
        assert_eq!(ack["queued_recipients"], 1);
        drop(runtime);
        initial
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        drop(initial);

        let ordinary = HostSessionRouter::new(config.clone());
        ordinary.reconcile_startup().unwrap();
        assert!(
            ordinary
                .resolve_local(Some(&created.session_id), "primary")
                .await
                .is_err()
        );
        assert!(ordinary.registry.list().unwrap().is_empty());
        drop(ordinary);
        let restarted = offline_custody_router(config);
        restarted.reconcile_startup().unwrap();
        let recoverable = restarted.list_recoverable_local_assignments().unwrap();
        assert_eq!(recoverable.len(), 1);
        assert_eq!(recoverable[0].session_id, created.session_id);
        assert_eq!(recoverable[0].name, "durable-local");

        // A previous write may have a timestamp ahead of the wall clock. The
        // restart transition must follow that record rather than sample an
        // earlier second and reject an otherwise valid restoration as stale.
        let future = current_unix_seconds().unwrap().saturating_add(60);
        let recoverable = restarted
            .local_assignments
            .record_retryable_recovery_failure(
                &created.session_id,
                recoverable[0].boot_generation,
                recoverable[0].assignment_generation,
                future,
                "retryable restart diagnostic".to_string(),
            )
            .unwrap();

        let restored = restarted
            .resolve_local(Some(&created.session_id), "primary")
            .await
            .unwrap();
        assert_eq!(restored.session_id, created.session_id);
        assert_eq!(restored.name, "durable-local");
        assert!(restored.socket_path.exists());
        let active = restarted
            .local_assignments
            .get(&created.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(active.state, LocalSessionAssignmentState::Active);
        assert!(active.updated_at_unix_seconds >= recoverable.updated_at_unix_seconds);
        assert!(restarted.list_leases(None, None, true).unwrap().is_empty());
        let next = restarted
            .checkpoint_local_assignment(&restored.session_id)
            .await
            .unwrap();
        let payload = snapshots
            .inspect_payload_async(&next.checkpoint.unwrap().snapshot_id)
            .await
            .unwrap();
        let recovered_state = payload.message_state.unwrap();
        assert_eq!(recovered_state.schema_version, 10);
        assert_eq!(recovered_state.next_sequence, first_state.next_sequence + 1);

        restarted
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// An explicit session kill is terminal for its local assignment. The
    /// committed checkpoint must not make the killed identity recoverable or
    /// eligible for default resolve-or-create reuse.
    #[tokio::test(flavor = "current_thread")]
    async fn explicit_kill_terminalizes_hosted_local_assignment() {
        use crate::control::{ControlConnectionState, decode_control_frame, encode_control_body};
        let root = test_root("killed-assignment");
        let config = test_config(&root);
        let router = offline_custody_router(config);
        let created = router
            .create_local(Some("kill-local".into()), Size::new(80, 24).unwrap())
            .await
            .unwrap();
        let id = created.session_id.clone();
        let assignment = router.local_assignments.get(&id).unwrap().unwrap();
        assert_eq!(assignment.state, LocalSessionAssignmentState::Active);
        assert!(assignment.checkpoint.is_some());
        let runtime = router.supervisor.lookup(&id).unwrap();
        let mut connection = ControlConnectionState::new(true, true);
        let initialize = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"init","method":"control/initialize","params":{"requested_role":"primary","requested_version":2,"client_name":"kill-test","client":{"name":"kill-test","interactive":true,"terminal":{"columns":80,"rows":24,"term":"xterm-256color"}}}}"#,
        );
        let initialized = runtime
            .actor()
            .handle_control_input_for_connection(initialize, 4096, connection)
            .await
            .unwrap();
        connection = initialized.connection;
        let (body, _) = decode_control_frame(&initialized.output, 4096).unwrap();
        let initialized_json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(initialized_json["result"]["granted_role"], "primary");
        let kill = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"kill","method":"session/kill","params":{"force":true,"idempotency_key":"explicit-kill-once"}}"#,
        );
        let killed = runtime
            .actor()
            .handle_control_input_for_connection(kill, 4096, connection)
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&killed.output, 4096).unwrap();
        let killed_json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(killed_json["result"]["killed"], true);
        drop(killed);
        let terminal = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let current = router.local_assignments.get(&id).unwrap().unwrap();
                if current.state != LocalSessionAssignmentState::Active {
                    break current;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(terminal.state, LocalSessionAssignmentState::Failed);
        assert!(
            terminal
                .failure
                .as_deref()
                .is_some_and(|failure| failure.contains("explicitly killed")),
            "{:?}",
            terminal.failure
        );
        assert!(
            router
                .list_recoverable_local_assignments()
                .unwrap()
                .is_empty()
        );
        assert!(router.resolve_local(Some(&id), "primary").await.is_err());
        let fresh = router
            .resolve_or_create_local(Size::new(80, 24).unwrap())
            .await
            .unwrap();
        assert_ne!(fresh.session_id, id);
        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// A missing hosted-local checkpoint fails closed, terminalizes only its
    /// durable assignment, and never allocates a replacement runtime.
    #[tokio::test(flavor = "current_thread")]
    async fn hosted_local_missing_checkpoint_fails_without_runtime_allocation() {
        let root = test_root("missing-checkpoint");
        let config = test_config(&root);
        let initial = HostSessionRouter::new(config.clone());
        let created = initial
            .create_local(
                Some("missing-local".to_string()),
                Size::new(80, 24).unwrap(),
            )
            .await
            .unwrap();
        let checkpointed = initial
            .checkpoint_local_assignment(&created.session_id)
            .await
            .unwrap();
        let checkpoint = checkpointed.checkpoint.as_ref().unwrap().clone();
        initial
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        drop(initial);
        local_checkpoint_repository(&config.config_root, &checkpoint.snapshot_id)
            .delete(&checkpoint.snapshot_id)
            .unwrap();

        let restarted = HostSessionRouter::new(config);
        restarted.reconcile_startup().unwrap();
        let error = restarted
            .resolve_local(Some(&created.session_id), "primary")
            .await
            .unwrap_err();
        assert_eq!(error.kind(), MezErrorKind::NotFound);
        let failed = restarted
            .local_assignments
            .get(&created.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(failed.state, LocalSessionAssignmentState::Failed);
        assert!(
            failed
                .failure
                .as_deref()
                .is_some_and(|failure| failure.contains("terminal"))
        );
        assert!(restarted.registry().list().unwrap().is_empty());
        assert!(restarted.snapshots().await.unwrap().iter().all(|snapshot| {
            snapshot.session_id != created.session_id
                || !matches!(
                    snapshot.state,
                    SessionSupervisorState::Starting
                        | SessionSupervisorState::Running
                        | SessionSupervisorState::Stopping
                )
        }));

        let _ = fs::remove_dir_all(root);
    }

    /// Hosted session publication uses compact, collision-free control and
    /// event socket names, and the longest cross-platform runtime root that
    /// fits both still creates and cleans up distinct sessions successfully.
    #[tokio::test(flavor = "current_thread")]
    async fn hosted_session_sockets_fit_the_cross_platform_path_budget() {
        let root = test_root("socket-budget");
        let mut component = format!("mez-hsp-{}-{:x}", std::process::id(), rand::random::<u64>());
        component.push_str(&"x".repeat(69usize.saturating_sub(component.len())));
        assert_eq!(component.len(), 69);
        let runtime_root = PathBuf::from("/tmp").join(component);
        fs::create_dir_all(&runtime_root).unwrap();
        fs::set_permissions(&runtime_root, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(runtime_root.as_os_str().as_encoded_bytes().len(), 74);

        let mut config = test_config(&root);
        config.runtime_root = runtime_root.clone();
        let router = HostSessionRouter::new(config);
        let first = router
            .create_local(Some("first".to_string()), Size::new(80, 24).unwrap())
            .await
            .unwrap();
        let second = router
            .create_local(Some("second".to_string()), Size::new(80, 24).unwrap())
            .await
            .unwrap();
        let first_event = auxiliary_socket_path_for_control_socket(
            &first.socket_path,
            AuxiliarySocketKind::Event,
        )
        .unwrap();
        let second_event = auxiliary_socket_path_for_control_socket(
            &second.socket_path,
            AuxiliarySocketKind::Event,
        )
        .unwrap();
        assert_ne!(first.socket_path, second.socket_path);
        assert_ne!(first_event, second_event);
        assert!(first.socket_path.starts_with(&runtime_root));
        assert!(second.socket_path.starts_with(&runtime_root));
        assert!(first_event.starts_with(&runtime_root));
        assert!(second_event.starts_with(&runtime_root));
        assert!(first.socket_path.exists());
        assert!(second.socket_path.exists());
        assert!(first_event.exists());
        assert!(second_event.exists());
        assert_eq!(router.registry().list().unwrap().len(), 2);

        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(!first.socket_path.exists());
        assert!(!second.socket_path.exists());
        assert!(!first_event.exists());
        assert!(!second_event.exists());
        let _ = fs::remove_dir_all(runtime_root);
        let _ = fs::remove_dir_all(root);
    }

    /// Hosted session creation validates its derived event socket before any
    /// listener or registry artifact is published.
    #[tokio::test(flavor = "current_thread")]
    async fn hosted_session_rejects_overlong_derived_event_socket_before_publication() {
        let root = test_root("event-socket-budget");
        let mut component = format!("mez-hep-{}-{:x}", std::process::id(), rand::random::<u64>());
        component.push_str(&"x".repeat(89usize.saturating_sub(component.len())));
        assert_eq!(component.len(), 89);
        let runtime_root = PathBuf::from("/tmp").join(component);
        fs::create_dir_all(&runtime_root).unwrap();
        fs::set_permissions(&runtime_root, fs::Permissions::from_mode(0o700)).unwrap();

        let mut config = test_config(&root);
        config.runtime_root = runtime_root.clone();
        let router = HostSessionRouter::new(config);
        let control_path =
            hosted_session_socket_path(&runtime_root, &mez_core::ids::SessionId::new('$', 1))
                .unwrap();
        let event_path = runtime_root.join("h1.event.sock");

        let error = router
            .create_local(
                Some("overlong-event".to_string()),
                Size::new(80, 24).unwrap(),
            )
            .await
            .unwrap_err();

        assert_eq!(error.kind(), MezErrorKind::InvalidArgs);
        assert!(error.message().contains("Unix socket limit"), "{error:?}");
        assert!(!control_path.exists());
        assert!(!event_path.exists());
        assert!(router.registry().list().unwrap().is_empty());
        assert!(router.snapshots().await.unwrap().is_empty());
        let _ = fs::remove_dir_all(runtime_root);
        let _ = fs::remove_dir_all(root);
    }

    /// Remote force-kill requires its distinct authority and revokes the
    /// durable lease before the runtime disappears.
    #[tokio::test(flavor = "current_thread")]
    async fn remote_force_kill_is_separately_authorized_and_lease_targeted() {
        let root = test_root("remote-force-kill");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("kill-owner", 1);
        let created = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("kill-me".to_string()),
                    idempotency_key: "kill-create".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();

        let denied = router
            .force_kill_remote(&principal, &created.lease.lease_id)
            .await
            .unwrap_err();
        assert_eq!(denied.kind(), MezErrorKind::Forbidden);
        assert_eq!(
            router.get_lease(&created.lease.lease_id).unwrap().state,
            RemoteSessionLeaseState::Active
        );

        let mut permitted = principal;
        permitted.host_routing.session_kill = true;
        let killed = router
            .force_kill_remote(&permitted, &created.lease.lease_id)
            .await
            .unwrap();
        assert_eq!(killed.state, RemoteSessionLeaseState::Revoked);
        tokio::time::timeout(Duration::from_secs(2), async {
            while router.supervisor.lookup(&created.lease.session_id).is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn remote_create_is_idempotent_quota_bounded_and_owner_scoped() {
        let root = test_root("remote-create");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("owner", 2);
        let first = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("first".to_string()),
                    idempotency_key: "create-first".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();
        let replay = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("first".to_string()),
                    idempotency_key: "create-first".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();
        assert_eq!(replay.lease.lease_id, first.lease.lease_id);
        assert_eq!(replay.runtime.session_id(), first.runtime.session_id());

        let conflict = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("changed".to_string()),
                    idempotency_key: "create-first".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(conflict.kind(), MezErrorKind::Conflict);

        let second = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("second".to_string()),
                    idempotency_key: "create-second".to_string(),
                    size: Size::new(100, 30).unwrap(),
                },
            )
            .await
            .unwrap();
        assert_ne!(second.lease.lease_id, first.lease.lease_id);
        let quota = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("third".to_string()),
                    idempotency_key: "create-third".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(quota.kind(), MezErrorKind::Conflict);
        assert_eq!(router.list_remote(&principal).unwrap().len(), 2);

        let explicit = router
            .resolve_remote(
                &principal,
                Some(&serde_json::json!({"name":"second"}).to_string()),
            )
            .await
            .unwrap();
        assert_eq!(explicit.lease.lease_id, second.lease.lease_id);
        let default = router.resolve_remote(&principal, None).await.unwrap();
        let expected_default = if first.lease.updated_at_unix_seconds
            > second.lease.updated_at_unix_seconds
            || (first.lease.updated_at_unix_seconds == second.lease.updated_at_unix_seconds
                && first.lease.lease_id < second.lease.lease_id)
        {
            &first
        } else {
            &second
        };
        assert_eq!(default.lease.lease_id, expected_default.lease.lease_id);

        let other = test_principal("other", 2);
        let denied = router
            .resolve_remote(
                &other,
                Some(&serde_json::json!({"session_id":first.lease.session_id}).to_string()),
            )
            .await
            .unwrap_err();
        assert_eq!(denied.kind(), MezErrorKind::NotFound);

        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Release and revocation commit their authority fences even when the
    /// supervised runtime has already exited before teardown can be requested.
    #[tokio::test(flavor = "current_thread")]
    async fn lease_authority_transitions_commit_before_runtime_cleanup() {
        let root = test_root("authority-before-cleanup");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("owner", 2);
        let released_runtime = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("release-first".to_string()),
                    idempotency_key: "release-first".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();
        let revoked_runtime = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("revoke-first".to_string()),
                    idempotency_key: "revoke-first".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();

        released_runtime
            .runtime
            .force_shutdown("test runtime exited before release".to_string())
            .await
            .unwrap();
        revoked_runtime
            .runtime
            .force_shutdown("test runtime exited before revocation".to_string())
            .await
            .unwrap();

        let _ = router
            .release_lease(&released_runtime.lease.lease_id, true)
            .await;
        let _ = router
            .revoke_lease(
                &revoked_runtime.lease.lease_id,
                Some("operator revoked lease".to_string()),
                true,
            )
            .await;

        assert_eq!(
            router
                .get_lease(&released_runtime.lease.lease_id)
                .unwrap()
                .state,
            RemoteSessionLeaseState::Released
        );
        let revoked = router.get_lease(&revoked_runtime.lease.lease_id).unwrap();
        assert_eq!(revoked.state, RemoteSessionLeaseState::Revoked);
        assert_eq!(revoked.failure.as_deref(), Some("operator revoked lease"));

        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// A remote create derives its reservation and activation from one captured
    /// instant, so a wall-clock second boundary cannot make activation carry an
    /// older timestamp than the reservation it completes.
    #[tokio::test(flavor = "current_thread")]
    async fn remote_create_activates_with_the_reservation_instant() {
        let root = test_root("create-single-instant");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("single-instant-owner", 2);
        let created = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("single-instant".to_string()),
                    idempotency_key: "create-single-instant".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();

        assert_eq!(
            created.lease.activated_at_unix_seconds,
            Some(created.lease.created_at_unix_seconds)
        );
        assert!(created.lease.updated_at_unix_seconds >= created.lease.created_at_unix_seconds);
        let persisted = router.leases.get(&created.lease.lease_id).unwrap().unwrap();
        assert_eq!(
            persisted.activated_at_unix_seconds,
            Some(persisted.created_at_unix_seconds)
        );

        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// A teardown failure after durable revocation remains tracked until a
    /// later maintenance pass successfully stops the fenced runtime.
    #[tokio::test(flavor = "current_thread")]
    async fn terminal_runtime_cleanup_retries_after_stop_failure() {
        let root = test_root("terminal-cleanup-retry");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("cleanup-owner", 1);
        let created = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("cleanup-retry".to_string()),
                    idempotency_key: "cleanup-retry".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();

        router.supervisor.fail_next_stop();
        let error = router
            .revoke_lease(
                &created.lease.lease_id,
                Some("test cleanup retry".to_string()),
                true,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("injected"), "{error}");
        assert_eq!(
            router.get_lease(&created.lease.lease_id).unwrap().state,
            RemoteSessionLeaseState::Revoked
        );
        assert!(router.supervisor.lookup(&created.lease.session_id).is_ok());
        router.supervisor.fail_next_stop();
        let retry_error = router
            .reconcile_terminal_runtime_cleanup()
            .await
            .unwrap_err();
        assert_eq!(retry_error.kind(), MezErrorKind::InvalidState);
        assert!(
            retry_error
                .message()
                .contains("terminal runtime cleanup failed for 1 sessions"),
            "{retry_error}"
        );
        assert!(router.supervisor.lookup(&created.lease.session_id).is_ok());
        assert_eq!(
            router.reconcile_terminal_runtime_cleanup().await.unwrap(),
            1
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while router.supervisor.lookup(&created.lease.session_id).is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            router.reconcile_terminal_runtime_cleanup().await.unwrap(),
            0
        );
        let _ = fs::remove_dir_all(root);
    }

    /// Novel create attempts are bounded per principal while retries using an
    /// already durable idempotency key bypass the admission counter.
    #[tokio::test(flavor = "current_thread")]
    async fn remote_create_rate_limit_preserves_idempotent_replay() {
        let root = test_root("create-rate-limit");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("rate-owner", 2);
        let created = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("rate-session".to_string()),
                    idempotency_key: "durable-rate-key".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();
        router.create_admission.lock().unwrap().insert(
            principal.trust_record_id.clone(),
            PrincipalCreateAdmission {
                window_started: Instant::now(),
                attempts: REMOTE_CREATE_RATE_LIMIT,
            },
        );
        let replay = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("rate-session".to_string()),
                    idempotency_key: "durable-rate-key".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();
        assert_eq!(replay.lease.lease_id, created.lease.lease_id);
        let limited = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("novel-rate-session".to_string()),
                    idempotency_key: "novel-rate-key".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(limited.kind(), MezErrorKind::RateLimited);
        assert_eq!(router.snapshots().await.unwrap().len(), 1);
        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Configured lease lifetime and per-principal ceilings combine by taking
    /// the strictest finite bound while zero retains an unlimited lease.
    #[test]
    fn lease_expiry_uses_strictest_configured_and_principal_bound() {
        assert_eq!(effective_lease_expiry(100, 0, None), None);
        assert_eq!(effective_lease_expiry(100, 300, None), Some(400));
        assert_eq!(effective_lease_expiry(100, 0, Some(120)), Some(220));
        assert_eq!(effective_lease_expiry(100, 300, Some(120)), Some(220));
        assert_eq!(effective_lease_expiry(100, 60, Some(120)), Some(160));
    }

    /// Entering the shared drain barrier fences every local and remote path
    /// that can admit or attach a session before shutdown enumerates runtimes.
    #[tokio::test(flavor = "current_thread")]
    async fn draining_fences_local_and_remote_session_admission() {
        let root = test_root("drain-admission");
        let router = HostSessionRouter::new(test_config(&root));
        let principal = test_principal("drain-owner", 3);
        let active = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("drain-active".to_string()),
                    idempotency_key: "drain-active-create".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap();
        let in_flight_admission = router.creation_lock.lock().await;
        let draining_router = router.clone();
        let drain_task = tokio::spawn(async move { draining_router.begin_draining().await });
        tokio::task::yield_now().await;
        assert_eq!(router.admission_state(), HostAdmissionState::Draining);
        assert!(!drain_task.is_finished());
        drop(in_flight_admission);
        drain_task.await.unwrap().unwrap();

        let local_create = router
            .create_local(Some("late-local".to_string()), Size::new(80, 24).unwrap())
            .await
            .unwrap_err();
        assert_eq!(local_create.kind(), MezErrorKind::Conflict);
        let local_resolve = router.resolve_local(None, "primary").await.unwrap_err();
        assert_eq!(local_resolve.kind(), MezErrorKind::Conflict);
        let remote_create = router
            .create_remote(
                &principal,
                RemoteSessionCreateRequest {
                    name: Some("late-remote".to_string()),
                    idempotency_key: "late-remote-create".to_string(),
                    size: Size::new(80, 24).unwrap(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(remote_create.kind(), MezErrorKind::Conflict);
        let active_attach = router
            .resolve_remote(
                &principal,
                Some(&serde_json::json!({"lease_id":active.lease.lease_id}).to_string()),
            )
            .await
            .unwrap_err();
        assert_eq!(active_attach.kind(), MezErrorKind::Conflict);
        assert_eq!(
            router.get_lease(&active.lease.lease_id).unwrap().state,
            RemoteSessionLeaseState::Active
        );

        router
            .shutdown_all(true, Duration::from_secs(2))
            .await
            .unwrap();
        router.mark_stopped().unwrap();
        assert_eq!(router.admission_state(), HostAdmissionState::Stopped);
        let _ = fs::remove_dir_all(root);
    }

    fn test_principal(id: &str, max: usize) -> RemotePrincipal {
        RemotePrincipal {
            trust_record_id: id.to_string(),
            endpoint_id: format!("endpoint-{id}"),
            role_ceiling: RemoteRoleCeiling::Primary,
            host_routing: RemoteHostRoutingAuthority {
                session_create: true,
                session_kill: false,
                session_list: true,
                session_attach_scope: RemoteSessionAttachScope::Own,
                max_active_leases: max,
                max_live_sessions: max,
                lease_lifetime_ceiling_seconds: None,
            },
            requested_role: RequestedRole::Primary,
        }
    }

    pub(in crate::host) fn test_config(root: &std::path::Path) -> HostSessionRouterConfig {
        HostSessionRouterConfig {
            runtime_root: root.join("runtime"),
            owner_uid: crate::runtime::current_effective_uid(),
            config_root: root.join("config"),
            config_layers: vec![ConfigLayer {
                name: "router-test".to_string(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: "[agents]\nshell_mode = \"pane\"\n[permissions]\nsandbox = \"policy-only\"\n"
                    .to_string(),
            }],
            shell: ResolvedShell::new(PathBuf::from("/bin/sh"), ShellSource::FallbackBinSh),
            max_sessions: 8,
            max_live_sessions: 8,
            default_session_policy: HostDefaultSessionPolicy::MostRecentAttachable,
            default_lease_lifetime_seconds: 0,
        }
    }

    fn test_root(label: &str) -> PathBuf {
        let label = label.chars().take(12).collect::<String>();
        let root = PathBuf::from("/tmp").join(format!(
            "mez-hr-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        root
    }
}
