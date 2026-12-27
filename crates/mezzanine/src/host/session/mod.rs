//! Reusable ownership boundary for one runtime session.
//!
//! A `SessionFactory` constructs exactly one `RuntimeSessionService` and one
//! `AsyncRuntimeSessionActor`, wires the session-scoped stores and workers, and
//! optionally publishes Unix listeners and a live registry record. The
//! resulting `SessionRuntime` is independent of CLI foreground concerns: a
//! caller may inject terminal or signal services when running it, while a
//! persistent host can retain the typed handle and route directly to the actor.
//!
//! Socket files, live registry publication, endpoint shutdown, actor shutdown,
//! and pane-process cleanup stay owned by this boundary so partial startup and
//! normal completion cannot leave session artifacts behind.
//! Actor cleanup errors reach completion only after owned panes are terminated;
//! an initiating supervision error retains precedence over later shutdown errors.

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

use mez_mux::layout::Size;
use mez_mux::process::PaneProcessRetirementOwner;
use mez_mux::session::Session;

use crate::config::ConfigLayer;
use crate::error::{MezError, Result};
#[cfg(test)]
use crate::host::async_runtime::drain_native_pane_retirement;
use crate::host::async_runtime::{
    AsyncRuntimeActorConfig, AsyncRuntimeControlConnectionConfig, AsyncRuntimeDaemonConfig,
    AsyncRuntimeDaemonListeners, AsyncRuntimeService, AsyncRuntimeServiceExit,
    AsyncRuntimeSessionActor, AsyncRuntimeSessionHandle, AsyncRuntimeSupervisionReport,
    NATIVE_PANE_RETIREMENT_TIMEOUT, build_async_runtime_daemon_services,
    build_async_runtime_session_services, drain_native_pane_retirement_for_attempt,
    supervise_async_runtime_services,
};
use crate::host::power_inhibition::{
    PowerInhibitionBackend, PowerInhibitionWorker, production_power_inhibition_service,
};
use crate::runtime::x11::RuntimeX11Proxy;
use crate::runtime::{
    RuntimeIrohShutdownHandle, RuntimeLifecycleState, RuntimePowerInhibitionStatus,
    RuntimeSessionService, ShutdownEvent, bind_control_socket, build_runtime_iroh_control_service,
};
use crate::security::auth::{AuthPaths, AuthStore};
use crate::security::project::{ProjectTrustStore, default_trust_database_path};
use crate::storage::registry::SessionRegistry;
use crate::storage::snapshot::{SessionSnapshotPayload, SnapshotRepository};
use crate::storage::token_usage::TokenUsageStore;
use crate::storage::transcript::AgentTranscriptStore;

mod native_custody;
#[cfg(test)]
pub(super) use native_custody::root_path as custody_root_for_tests;
#[allow(
    dead_code,
    reason = "the persistent host consumes the completed supervisor in the next architecture phase"
)]
mod supervisor;
mod teardown;

#[allow(
    unused_imports,
    reason = "the persistent host consumes these supervisor contracts in the next architecture phase"
)]
pub(crate) use supervisor::{
    NativeContinuationScope, PreparedCliNativeRetry, SessionSupervisor, SessionSupervisorSnapshot,
    SessionSupervisorState,
};

/// Configuration layers and protected storage root used by one session.
#[derive(Debug, Clone)]
pub(crate) struct SessionRuntimeConfig {
    /// Ordered configuration layers initialized before pane startup.
    pub(crate) layers: Vec<ConfigLayer>,
    /// Primary configuration root containing session-scoped stores.
    pub(crate) root: PathBuf,
}

/// Selects initial or checkpoint-restored pane startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionRuntimeStartup {
    /// Starts the default pane, optionally with an explicit command.
    Initial {
        /// Explicit initial pane command.
        explicit_command: Option<String>,
        /// Explicit caller launch directory, or the daemon directory for compatibility.
        start_directory: Option<PathBuf>,
        /// Bounded environment overrides accepted by the local host boundary.
        environment: Option<Vec<(String, String)>>,
    },
    /// Seeds terminal state and starts fresh processes from a snapshot payload.
    RestoredSnapshot {
        /// Versioned snapshot payload used to seed the runtime.
        payload: Box<SessionSnapshotPayload>,
        /// Optional command used for every restorable pane.
        restart_command: Option<String>,
    },
}

/// Optional Unix publication owned by one session runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSocketPublication {
    /// Control-socket path retained in session metadata.
    pub(crate) control_path: PathBuf,
    /// Whether the runtime binds and serves the control socket.
    pub(crate) publish_control: bool,
    /// Optional message-protocol socket.
    pub(crate) message_path: Option<PathBuf>,
    /// Optional event-protocol socket.
    pub(crate) event_path: Option<PathBuf>,
    /// Whether to publish the session in the live registry beside the control socket.
    pub(crate) publish_registry: bool,
}

/// Per-session listener and delivery limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionRuntimeLimits {
    /// Maximum accepted control connections.
    pub(crate) max_control_connections: u64,
    /// Maximum accepted message connections.
    pub(crate) max_message_connections: u64,
    /// Maximum accepted event connections.
    pub(crate) max_event_connections: u64,
    /// Maximum event batches delivered on one connection.
    pub(crate) max_event_batches_per_connection: u64,
}

impl Default for SessionRuntimeLimits {
    fn default() -> Self {
        Self {
            max_control_connections: u64::MAX,
            max_message_connections: u64::MAX,
            max_event_connections: u64::MAX,
            max_event_batches_per_connection: u64::MAX,
        }
    }
}

/// Complete construction request for one isolated session runtime.
#[derive(Debug)]
pub(crate) struct SessionFactoryRequest {
    /// Prepared session model with a stable identity.
    pub(crate) session: Session,
    /// Owner UID accepted by local Unix listeners.
    pub(crate) owner_uid: u32,
    /// Session creation timestamp persisted to discovery metadata.
    pub(crate) created_at_unix_seconds: u64,
    /// Runtime configuration layers and storage root.
    pub(crate) config: SessionRuntimeConfig,
    /// Optional local publication paths.
    pub(crate) sockets: SessionSocketPublication,
    /// Listener and delivery limits.
    pub(crate) limits: SessionRuntimeLimits,
    /// Initial or restored startup operation.
    pub(crate) startup: SessionRuntimeStartup,
}

/// Constructs reusable one-actor session runtimes.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SessionFactory;

/// Test-local post-spawn observation only; child ownership remains in the real
/// manager. `true` release injects a labelled registry-boundary failure, while
/// dropping the start future exercises actual factory cancellation cleanup.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct NativePaneStartupProbe {
    spawned: tokio::sync::oneshot::Sender<Vec<(u32, Option<u64>)>>,
    release: tokio::sync::oneshot::Receiver<bool>,
}

impl SessionFactory {
    /// Constructs and readies one isolated session runtime.
    ///
    /// The returned handle is usable immediately. Any error removes sockets
    /// and registry publication created during this attempt. Pane startup is
    /// deliberately last among fallible configuration and binding work.
    #[cfg(test)]
    pub(crate) async fn create(request: SessionFactoryRequest) -> Result<SessionRuntime> {
        Self::create_with_native_owner(request, PaneProcessRetirementOwner::default(), None).await
    }

    /// Constructs a session under a mandatory preexisting native owner.
    /// The host/foreground caller retains this owner across startup failure,
    /// cancellation, runtime failure and later bounded cleanup retries.
    pub(crate) async fn create_with_native_owner(
        request: SessionFactoryRequest,
        native: PaneProcessRetirementOwner,
        #[cfg(test)] native_probe: Option<NativePaneStartupProbe>,
    ) -> Result<SessionRuntime> {
        Self::create_owned(
            request,
            native,
            false,
            Default::default(),
            #[cfg(test)]
            native_probe,
        )
        .await
    }

    /// Hosted-local fresh/recovered native custody startup. Ordinary non-hosted
    /// construction and generic imports cannot select this path.
    pub(crate) async fn create_with_native_custody(
        request: SessionFactoryRequest,
        native: PaneProcessRetirementOwner,
        #[cfg(test)] native_probe: Option<NativePaneStartupProbe>,
    ) -> Result<SessionRuntime> {
        Self::create_owned(
            request,
            native,
            true,
            Default::default(),
            #[cfg(test)]
            native_probe,
        )
        .await
    }

    /// Runs the same complete factory with an explicit fixture clock dependency.
    /// This seam changes no source/context qualification or publication ordering.
    #[cfg(test)]
    async fn create_with_custody_clock_for_tests(
        request: SessionFactoryRequest,
        native: PaneProcessRetirementOwner,
        clock_source: crate::host::native_clock::custody::ClockSource,
    ) -> Result<SessionRuntime> {
        Self::create_owned(request, native, true, clock_source, None).await
    }

    /// Composes one runtime, delaying native recovery publication until qualified.
    async fn create_owned(
        request: SessionFactoryRequest,
        native: PaneProcessRetirementOwner,
        durable_custody: bool,
        clock_source: crate::host::native_clock::custody::ClockSource,
        #[cfg(test)] native_probe: Option<NativePaneStartupProbe>,
    ) -> Result<SessionRuntime> {
        validate_request(&request)?;
        let session_id = request.session.id.to_string();
        if !durable_custody {
            native_custody::require_no_original(&request.config.root, &session_id)?;
        }
        let registry = request
            .sockets
            .publish_registry
            .then(|| registry_for_control_path(&request.sockets.control_path, request.owner_uid))
            .transpose()?;
        let mut artifacts = SessionRuntimeArtifacts::new(session_id.clone());

        let early_listeners = if durable_custody {
            None
        } else {
            Some(native_custody::bind_listeners(
                &request.sockets,
                request.owner_uid,
                &mut artifacts,
            )?)
        };
        let mut startup = Some(request.startup);

        let mut service = RuntimeSessionService::with_event_log(
            request.session,
            request.sockets.control_path.clone(),
            request.created_at_unix_seconds,
            1024,
            4096,
        )?;
        service.install_native_pane_retirement_owner(native)?;
        if let Some(registry) = registry.clone() {
            service.set_session_registry(registry);
        }
        let config_root = request.config.root.clone();
        #[cfg(test)]
        let mut startup_timing =
            crate::host::iroh::initialize_diagnostics::InitializeDiagnostics::new();
        #[cfg(test)]
        startup_timing.advance("session-dependencies");
        let ordinary_initial = !durable_custody
            && matches!(
                startup.as_ref(),
                Some(SessionRuntimeStartup::Initial { .. })
            );
        let (snapshots, initial_transcript) = initialize_session_dependencies(
            &mut service,
            request.config,
            request.created_at_unix_seconds,
            ordinary_initial,
        )
        .await?;
        let prepared_native = if durable_custody {
            Some(
                native_custody::prepare(
                    &mut service,
                    startup
                        .take()
                        .ok_or_else(|| MezError::invalid_state("native startup input missing"))?,
                    &config_root,
                    clock_source,
                )
                .await?,
            )
        } else {
            None
        };
        let AsyncRuntimeDaemonListeners {
            control: control_listener,
            message: message_listener,
            event: event_listener,
        } = match early_listeners {
            Some(listeners) => listeners,
            None => {
                native_custody::bind_listeners(&request.sockets, request.owner_uid, &mut artifacts)?
            }
        };
        #[cfg(test)]
        startup_timing.advance("session-services");
        let x11_policy = service.configured_iroh_transport_policy()?.x11;
        service.set_applied_runtime_x11_policy(x11_policy.clone());
        let x11_proxy = if x11_policy.enabled {
            let proxy = RuntimeX11Proxy::prepare_with_policy(&config_root, x11_policy)?;
            service.set_runtime_x11_proxy(proxy.handle());
            Some(proxy)
        } else {
            None
        };
        let iroh_endpoint = service.bind_configured_iroh_endpoint().await?;
        let (power_inhibition_handle, power_inhibition_worker) =
            production_power_inhibition_service();
        service.install_active_turn_power_inhibition(power_inhibition_handle);
        spawn_auth_refresh_if_needed(&service);
        let daemon_config = AsyncRuntimeDaemonConfig {
            control: AsyncRuntimeControlConnectionConfig::new(1024 * 1024, request.owner_uid)?,
            snapshots: Some(snapshots.clone()),
            max_control_connections: if control_listener.is_some() {
                request.limits.max_control_connections
            } else {
                0
            },
            max_message_connections: if message_listener.is_some() {
                request.limits.max_message_connections
            } else {
                0
            },
            max_event_connections: if event_listener.is_some() {
                request.limits.max_event_connections
            } else {
                0
            },
            max_event_batches_per_connection: request.limits.max_event_batches_per_connection,
            ..AsyncRuntimeDaemonConfig::default()
        };
        validate_daemon_config_for_publication(
            &daemon_config,
            control_listener.is_some() || message_listener.is_some() || event_listener.is_some(),
        )?;

        #[cfg(test)]
        startup_timing.advance("pane-startup");
        let mut message_root = None;
        let started = match prepared_native {
            Some(prepared) => prepared
                .start_panes(&mut service)
                .map(|root| message_root = Some(root)),
            None => start_session_with_transcript(
                &mut service,
                startup
                    .take()
                    .ok_or_else(|| MezError::invalid_state("session startup input missing"))?,
                initial_transcript,
            ),
        };
        if let Err(error) = started {
            service.release_native_panes_for_retirement();
            return Err(error);
        }
        #[cfg(test)]
        let injected_registry_failure = if let Some(probe) = native_probe {
            let witnesses = service
                .pane_processes()
                .tracked_running_pane_ids()
                .into_iter()
                .filter_map(|id| service.pane_processes().primary_pid(&id))
                .map(|pid| (pid, mez_mux::process::process_start_token_for_pid(pid)))
                .collect();
            let _ = probe.spawned.send(witnesses);
            probe.release.await.unwrap_or(true)
        } else {
            false
        };
        #[cfg(test)]
        startup_timing.advance("registry-publication");
        let registry_update = service.persist_registry_update();
        if registry_update.is_ok() {
            artifacts.registry =
                registry.map(|registry| (registry, request.sockets.control_path.clone()));
        }
        #[cfg(test)]
        let registry_update = if injected_registry_failure {
            Err(MezError::invalid_state(
                "injected post-spawn registry-boundary failure",
            ))
        } else {
            registry_update
        };
        if let Err(error) = registry_update {
            service.release_native_panes_for_retirement();
            return Err(error);
        }
        #[cfg(test)]
        startup_timing.advance("actor-construction");
        let attached_client_size = service.session().authoritative_size;
        let (handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default())?;
        if let Some(root) = message_root {
            actor.register_message_custody(root)?;
        }
        let listeners = AsyncRuntimeDaemonListeners {
            control: control_listener,
            message: message_listener,
            event: event_listener,
        };
        let has_unix_listener =
            listeners.control.is_some() || listeners.message.is_some() || listeners.event.is_some();
        let services_result = if has_unix_listener {
            build_async_runtime_daemon_services(handle.clone(), listeners, daemon_config.clone())
        } else {
            build_async_runtime_session_services(handle.clone(), &daemon_config)
        };
        let mut services = match services_result {
            Ok(services) => services,
            Err(error) => {
                actor.release_owned_native_panes();
                return Err(error);
            }
        };
        if let Some(proxy) = x11_proxy {
            services.push(build_runtime_x11_proxy_service(proxy));
        }
        let iroh_shutdown = iroh_endpoint
            .as_ref()
            .map(|endpoint| endpoint.shutdown_handle());
        let has_iroh_listener = iroh_endpoint.is_some();
        if let Some(endpoint) = iroh_endpoint {
            services.push(build_runtime_iroh_control_service(
                endpoint,
                handle.clone(),
                daemon_config.control,
                daemon_config.snapshots.clone(),
            ));
        }
        services.push(build_power_inhibition_service(power_inhibition_worker));
        services.push(build_provider_refresh_service(handle.clone()));
        if !has_unix_listener && !has_iroh_listener {
            services.push(build_actor_lifetime_service(handle.clone()));
        }

        #[cfg(test)]
        startup_timing.complete();
        Ok(SessionRuntime {
            handle: SessionRuntimeHandle {
                session_id,
                actor: handle,
            },
            actor: Some(actor),
            services: Some(services),
            iroh_shutdown,
            _artifacts: artifacts,
            attached_client_size,
        })
    }
}

/// Cloneable control and lifecycle handle for one session actor.
#[derive(Debug, Clone)]
pub(crate) struct SessionRuntimeHandle {
    session_id: String,
    actor: AsyncRuntimeSessionHandle,
}

impl SessionRuntimeHandle {
    /// Shares native ownership independently of the actor's lifecycle/channel.
    pub(crate) fn native_retirement_owner(&self) -> PaneProcessRetirementOwner {
        self.actor.native_pane_retirement.clone()
    }

    /// Stable session identity owned by this handle.
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Underlying session actor handle used by connection and terminal adapters.
    pub(crate) fn actor(&self) -> &AsyncRuntimeSessionHandle {
        &self.actor
    }

    /// Current actor-owned lifecycle state.
    pub(crate) async fn lifecycle_state(&self) -> Result<RuntimeLifecycleState> {
        self.actor.lifecycle_state().await
    }

    /// Current actor-owned, secret-free power-inhibition status.
    pub(crate) async fn power_inhibition_status(
        &self,
    ) -> Result<Option<RuntimePowerInhibitionStatus>> {
        self.actor.power_inhibition_status().await
    }

    /// Requests graceful teardown through the typed supervisor event boundary.
    pub(crate) async fn graceful_shutdown(&self, reason: impl Into<String>) -> Result<()> {
        self.request_supervisor_shutdown(reason, false).await
    }

    /// Forces session teardown through the typed supervisor event boundary.
    pub(crate) async fn force_shutdown(&self, reason: impl Into<String>) -> Result<()> {
        self.request_supervisor_shutdown(reason, true).await
    }

    async fn request_supervisor_shutdown(
        &self,
        reason: impl Into<String>,
        force: bool,
    ) -> Result<()> {
        self.native_retirement_owner().request_shutdown(force);
        let lifecycle = self.actor.lifecycle_state_watcher();
        let admission = self
            .actor
            .admit_owner_shutdown(ShutdownEvent {
                reason: reason.into(),
                force,
                failed: false,
            })
            .await?;
        let state = *lifecycle.borrow();
        Self::resolve_owner_shutdown_admission(admission, state)
    }

    /// Classifies only the typed transport outcome against the same handle's
    /// watched intent. Genuine actor errors never enter this predicate. This
    /// proves redundant admission only, not runtime or native completion.
    fn resolve_owner_shutdown_admission(
        admission: crate::host::async_runtime::ShutdownEventAdmission,
        state: RuntimeLifecycleState,
    ) -> Result<()> {
        match admission {
            crate::host::async_runtime::ShutdownEventAdmission::Admitted => Ok(()),
            crate::host::async_runtime::ShutdownEventAdmission::TransportUnavailable(error) => {
                // Same-handle terminal intent proves only redundant admission.
                // The supervisor still requires exact completion and native wait.
                if matches!(
                    state,
                    RuntimeLifecycleState::Stopping | RuntimeLifecycleState::Killed
                ) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }
}

/// Ready one-session runtime with actor, workers, and cleanup ownership.
pub(crate) struct SessionRuntime {
    handle: SessionRuntimeHandle,
    actor: Option<AsyncRuntimeSessionActor>,
    services: Option<Vec<AsyncRuntimeService>>,
    iroh_shutdown: Option<RuntimeIrohShutdownHandle>,
    _artifacts: SessionRuntimeArtifacts,
    attached_client_size: Size,
}

impl std::fmt::Debug for SessionRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionRuntime")
            .field("session_id", &self.handle.session_id())
            .field("attached_client_size", &self.attached_client_size)
            .finish_non_exhaustive()
    }
}

impl SessionRuntime {
    /// Returns a cloneable session lifecycle and actor handle.
    pub(crate) fn handle(&self) -> SessionRuntimeHandle {
        self.handle.clone()
    }

    /// Authoritative size captured after startup and before actor handoff.
    pub(crate) fn attached_client_size(&self) -> Size {
        self.attached_client_size
    }

    /// Runs actor and per-session services to completion.
    ///
    /// `additional_services` is intended for owner-specific adapters such as a
    /// foreground terminal. Cancellation closes Iroh first, requests actor
    /// shutdown after workers settle, terminates remaining pane processes, and
    /// finally drops the artifact guard.
    pub(crate) async fn run<C>(
        mut self,
        mut additional_services: Vec<AsyncRuntimeService>,
        cancellation: C,
    ) -> Result<SessionRuntimeCompletion>
    where
        C: Future<Output = ()>,
    {
        let mut services = self
            .services
            .take()
            .ok_or_else(|| MezError::invalid_state("session runtime services are unavailable"))?;
        services.append(&mut additional_services);
        let shutdown_handle = self.handle.actor.clone();
        let iroh_shutdown = self.iroh_shutdown.take();
        let actor = self
            .actor
            .take()
            .ok_or_else(|| MezError::invalid_state("session runtime actor is unavailable"))?;
        let daemon = async move {
            let close = iroh_shutdown.map(|endpoint| move || async move { endpoint.close().await });
            let (result, endpoint_close) =
                teardown::supervise_and_close_endpoint(services, cancellation, close).await;
            let shutdown = shutdown_handle.request_final_shutdown().await;
            (result, endpoint_close, shutdown)
        };
        let ((supervision, endpoint_close, shutdown), mut actor_exit) =
            tokio::join!(daemon, actor.run());
        // The joined actor retains cleanup evidence even if an earlier caller
        // received (or dropped) its reply. Stopping alone proves no cleanup.
        let shutdown = match (shutdown, actor_exit.shutdown_result.take()) {
            (_, Some(Err(error))) | (Ok(Err(error)), _) => Err(error),
            (Err(_), Some(Ok(_)))
                if matches!(
                    actor_exit.service.lifecycle_state(),
                    RuntimeLifecycleState::Stopping | RuntimeLifecycleState::Killed
                ) =>
            {
                Ok(())
            }
            (Err(error), _) => Err(error),
            (Ok(Ok(_)), _) => Ok(()),
        };
        // Preserve the initiating outcome and later actor/native failures.
        // Reporting an additional error never changes exact native custody.
        let shutdown_failed = supervision.is_err() || shutdown.is_err();
        let mut failures = crate::error::TeardownErrors::default();
        let supervision = match supervision {
            Ok(report) => Some(report),
            Err(error) => {
                failures.record("service supervision", error);
                None
            }
        };
        if let Err(error) = endpoint_close {
            failures.record("session Iroh shutdown", error);
        }
        if let Err(error) = shutdown {
            failures.record("actor shutdown", error);
        }
        let native = self.handle.native_retirement_owner();
        let attempt = native.initial_shutdown_attempt(
            shutdown_failed
                || matches!(
                    actor_exit.service.lifecycle_state(),
                    RuntimeLifecycleState::Killed | RuntimeLifecycleState::Failed
                ),
        );
        native.seal();
        actor_exit.service.release_native_panes_for_retirement();
        let cleanup = match attempt {
            Ok(Some(attempt)) => {
                drain_native_pane_retirement_for_attempt(
                    &native,
                    &attempt,
                    tokio::time::Instant::from_std(attempt.deadline()),
                )
                .await
            }
            Ok(None) => native
                .cleanup_failure()
                .map_or(Ok(()), |failure| Err(MezError::invalid_state(failure))),
            Err(error) => Err(error.into()),
        };
        if let Err(error) = cleanup {
            failures.record("native cleanup", error);
        }
        failures.finish()?;
        // An absent report always records a service failure before cleanup.
        let supervision = supervision.ok_or_else(|| {
            MezError::invalid_state("session runtime lost its supervision report")
        })?;
        Ok(SessionRuntimeCompletion {
            service: actor_exit.service,
            supervision,
        })
    }
}

impl Drop for SessionRuntime {
    fn drop(&mut self) {
        if let Some(actor) = self.actor.as_mut() {
            actor.release_owned_native_panes();
        }
    }
}

/// Final state returned after one session runtime has stopped and cleaned up.
#[derive(Debug)]
pub(crate) struct SessionRuntimeCompletion {
    /// Session service recovered from the stopped actor.
    pub(crate) service: RuntimeSessionService,
    /// Named service supervision report.
    pub(crate) supervision: AsyncRuntimeSupervisionReport,
}

#[derive(Debug)]
struct SessionRuntimeArtifacts {
    paths: Vec<PathBuf>,
    registry: Option<(SessionRegistry, PathBuf)>,
    session_id: String,
}

impl SessionRuntimeArtifacts {
    fn new(session_id: String) -> Self {
        Self {
            paths: Vec::new(),
            registry: None,
            session_id,
        }
    }

    fn track_path(&mut self, path: PathBuf) {
        self.paths.push(path);
    }
}

impl Drop for SessionRuntimeArtifacts {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = fs::remove_file(path);
        }
        if let Some((registry, socket)) = &self.registry {
            let _ = registry.remove_for_socket(&self.session_id, socket);
        }
    }
}

fn validate_request(request: &SessionFactoryRequest) -> Result<()> {
    if request.sockets.publish_registry && !request.sockets.publish_control {
        return Err(MezError::invalid_args(
            "session registry publication requires a control socket listener",
        ));
    }
    if request.sockets.publish_control && request.limits.max_control_connections == 0 {
        return Err(MezError::invalid_args(
            "published control socket requires a positive connection limit",
        ));
    }
    if request.sockets.message_path.is_some() && request.limits.max_message_connections == 0 {
        return Err(MezError::invalid_args(
            "published message socket requires a positive connection limit",
        ));
    }
    if request.sockets.event_path.is_some() && request.limits.max_event_connections == 0 {
        return Err(MezError::invalid_args(
            "published event socket requires a positive connection limit",
        ));
    }
    Ok(())
}

fn registry_for_control_path(path: &Path, owner_uid: u32) -> Result<SessionRegistry> {
    let root = path.parent().map(PathBuf::from).ok_or_else(|| {
        MezError::invalid_args("control socket path must have a parent directory")
    })?;
    Ok(SessionRegistry::new(root, owner_uid))
}

fn bind_optional_listener(
    enabled: bool,
    path: &Path,
    owner_uid: u32,
) -> Result<Option<tokio::net::UnixListener>> {
    enabled.then(|| bind_listener(path, owner_uid)).transpose()
}

fn bind_optional_path(
    path: Option<&Path>,
    owner_uid: u32,
) -> Result<Option<tokio::net::UnixListener>> {
    path.map(|path| bind_listener(path, owner_uid)).transpose()
}

fn bind_listener(path: &Path, owner_uid: u32) -> Result<tokio::net::UnixListener> {
    let listener = bind_control_socket(path, owner_uid)?;
    listener.set_nonblocking(true)?;
    tokio::net::UnixListener::from_std(listener).map_err(Into::into)
}

/// Keeps catalog omissions tied to the exact checkpoint used to select them.
struct InitialTranscriptRestore {
    records: Vec<mez_agent::transcript::AgentSessionMetadata>,
    refusals: std::collections::BTreeMap<String, mez_transcript_store::TranscriptStoreError>,
}

async fn initialize_session_dependencies(
    service: &mut RuntimeSessionService,
    config: SessionRuntimeConfig,
    created_at_unix_seconds: u64,
    ordinary_initial: bool,
) -> Result<(SnapshotRepository, Option<InitialTranscriptRestore>)> {
    service.set_config_root(config.root.clone());
    let token_usage_store = TokenUsageStore::under_config_root(&config.root);
    token_usage_store
        .initialize(created_at_unix_seconds)
        .map_err(|error| error.with_context("required token usage store unavailable"))?;
    service.set_token_usage_store(token_usage_store);
    let transcript_store = AgentTranscriptStore::under_config_root(config.root.clone());
    let transcript_error =
        |error| MezError::from(error).with_context("required agent transcript store unavailable");
    let initial_transcript = if ordinary_initial {
        let session = service.session();
        let records = transcript_store
            .load_agent_session_metadata(session.id.as_str())
            .map_err(transcript_error)?;
        let eligible = records
            .iter()
            .filter(|record| {
                session.windows().iter().any(|window| {
                    window
                        .panes()
                        .iter()
                        .any(|pane| pane.id.as_str() == record.pane_id)
                })
            })
            .map(|record| record.conversation_id.as_str())
            .collect();
        let refusals = transcript_store
            .initialize_for_initial_startup(created_at_unix_seconds, &eligible)
            .map_err(transcript_error)?;
        (!refusals.is_empty()).then_some(InitialTranscriptRestore { records, refusals })
    } else {
        transcript_store
            .initialize(created_at_unix_seconds)
            .map_err(transcript_error)?;
        None
    };
    // Select once before restoration and visibility. Both direct reservations
    // and ordered effects retain this same destination and writer protocol.
    service.set_agent_transcript_store(
        transcript_store
            .with_recorded_presentation()
            .map_err(transcript_error)?,
    );
    service.set_auth_store(AuthStore::new(AuthPaths::under_config_root(&config.root)));
    let trust_path = default_trust_database_path(&config.root);
    service.set_project_trust_store(
        ProjectTrustStore::load_from_file(&trust_path)?,
        Some(trust_path),
    );
    let snapshots = SnapshotRepository::new(config.root.join("layouts"));
    service.set_snapshot_repository(snapshots.clone());
    service
        .initialize_config_layers_async(config.layers)
        .await?;
    Ok((snapshots, initial_transcript))
}

fn spawn_auth_refresh_if_needed(service: &RuntimeSessionService) {
    let Some(auth_store) = service.auth_store().cloned() else {
        return;
    };
    let leeway_seconds = service.provider_auth_refresh_leeway_seconds();
    let _ = spawn_auth_store_refresh_if_needed(auth_store, leeway_seconds);
}

/// Starts a best-effort provider credential refresh only when its leeway requires one.
///
/// The boolean result lets startup regression tests verify that ordinary fresh
/// credentials do not schedule network work while keeping the policy with the
/// runtime owner that consumes it.
pub(crate) fn spawn_auth_store_refresh_if_needed(
    auth_store: AuthStore,
    leeway_seconds: u64,
) -> bool {
    match auth_store.openai_refresh_needed_with_leeway(leeway_seconds) {
        Ok(true) => {
            tokio::spawn(async move {
                let _ = auth_store
                    .refresh_openai_provider_credential_if_needed_with_leeway_async(leeway_seconds)
                    .await;
            });
            true
        }
        Ok(false) | Err(_) => false,
    }
}

fn start_session(
    service: &mut RuntimeSessionService,
    startup: SessionRuntimeStartup,
) -> Result<()> {
    start_session_with_transcript(service, startup, None)
}

fn start_session_with_transcript(
    service: &mut RuntimeSessionService,
    startup: SessionRuntimeStartup,
    initial_transcript: Option<InitialTranscriptRestore>,
) -> Result<()> {
    match startup {
        SessionRuntimeStartup::Initial {
            explicit_command,
            start_directory,
            environment,
        } => {
            service.start_initial_pane_process_with_launch_context(
                explicit_command.as_deref(),
                start_directory.as_deref(),
                environment.as_deref(),
            )?;
            let (records, refusals) = match initial_transcript {
                Some(initial) => (Some(initial.records), initial.refusals),
                None => (None, Default::default()),
            };
            service.restore_agent_sessions_for_initial_startup(records, refusals)?;
            Ok(())
        }
        SessionRuntimeStartup::RestoredSnapshot {
            payload,
            restart_command,
        } => {
            let prior_message_state = service.message_service().snapshot_state()?;
            let restored = (|| -> Result<()> {
                service.restore_message_state_for_restored_snapshot(&payload)?;
                service.seed_terminal_screens_from_snapshot_payload(&payload)?;
                service
                    .restore_agent_sessions_for_restored_snapshot(payload.payload_version < 6)?;
                service.restart_restored_pane_processes(restart_command.as_deref())?;
                Ok(())
            })();
            if restored.is_err() {
                *service.message_service_mut() =
                    mez_agent::messaging::MessageService::from_snapshot_state(
                        &prior_message_state,
                    )?;
            }
            restored
        }
    }
}

fn validate_daemon_config_for_publication(
    config: &AsyncRuntimeDaemonConfig,
    has_listener: bool,
) -> Result<()> {
    if has_listener {
        config.validate()
    } else if config.message_max_content_length == 0 || config.message_fanout_limit == 0 {
        Err(MezError::invalid_args(
            "session runtime worker limits must be greater than zero",
        ))
    } else {
        Ok(())
    }
}

fn build_provider_refresh_service(handle: AsyncRuntimeSessionHandle) -> AsyncRuntimeService {
    AsyncRuntimeService::new_auxiliary("startup-provider-info-refresh", async move {
        let _ = handle.refresh_provider_info().await;
        Ok(AsyncRuntimeServiceExit::completed(1))
    })
}

fn build_runtime_x11_proxy_service(proxy: RuntimeX11Proxy) -> AsyncRuntimeService {
    // Auxiliary describes lifetime only: feature-local listener degradation is
    // explicitly fenced by serve(), while ownership corruption still returns
    // Err and remains fatal to supervision.
    AsyncRuntimeService::new_auxiliary("x11-proxy", async move {
        let handled = proxy.serve().await?;
        Ok(AsyncRuntimeServiceExit::completed(handled))
    })
}

fn build_power_inhibition_service(
    worker: PowerInhibitionWorker<Box<dyn PowerInhibitionBackend>>,
) -> AsyncRuntimeService {
    AsyncRuntimeService::new_auxiliary("host-power-inhibition", async move {
        let work_units = tokio::task::spawn_blocking(move || worker.run())
            .await
            .map(|report| report.work_units)
            .unwrap_or(0);
        Ok(AsyncRuntimeServiceExit::completed(work_units))
    })
}

fn build_actor_lifetime_service(handle: AsyncRuntimeSessionHandle) -> AsyncRuntimeService {
    AsyncRuntimeService::new("session-lifetime", async move {
        let mut lifecycle = handle.lifecycle_state_watcher();
        loop {
            if matches!(
                *lifecycle.borrow(),
                RuntimeLifecycleState::Stopping
                    | RuntimeLifecycleState::Killed
                    | RuntimeLifecycleState::Failed
            ) {
                return Ok(AsyncRuntimeServiceExit::shutdown(0));
            }
            if lifecycle.changed().await.is_err() {
                return Ok(AsyncRuntimeServiceExit::completed(0));
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use crate::config::{ConfigFormat, ConfigScope};
    use crate::host::power_inhibition::{
        PowerInhibitionBackendKind, PowerInhibitionController, PowerInhibitionLease,
        PowerInhibitionMode, PowerInhibitionResource, power_inhibition_service,
    };
    use crate::host::shell::{ResolvedShell, ShellSource};
    use mez_core::ids::SessionId;

    use super::*;

    mod teardown;

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

    /// Production X11 composition is auxiliary lifetime work, not a primary
    /// session owner. Once primary services drain, its idle listener must be
    /// retired without keeping the actor's shutdown coupling alive indefinitely.
    #[tokio::test]
    async fn x11_proxy_builder_does_not_extend_primary_service_lifetime() {
        let root = std::env::temp_dir().join(format!(
            "mez-x11-builder-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let proxy = RuntimeX11Proxy::prepare(&root).unwrap();
        let report = tokio::time::timeout(
            Duration::from_secs(2),
            supervise_async_runtime_services(
                vec![
                    build_runtime_x11_proxy_service(proxy),
                    AsyncRuntimeService::new("primary", async {
                        Ok(AsyncRuntimeServiceExit::completed(0))
                    }),
                ],
                std::future::pending(),
            ),
        )
        .await
        .expect("optional X11 listener must not retain primary session lifetime")
        .unwrap();
        assert!(!report.shutdown_requested);
        assert_eq!(report.services.len(), 2);
        assert!(
            report
                .services
                .iter()
                .any(|service| service.name == "x11-proxy")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[derive(Debug)]
    struct PanickingPowerInhibitionBackend;

    impl PowerInhibitionBackend for PanickingPowerInhibitionBackend {
        fn kind(&self) -> PowerInhibitionBackendKind {
            PowerInhibitionBackendKind::Test
        }

        fn acquire(
            &mut self,
            _: PowerInhibitionResource,
        ) -> std::result::Result<Box<dyn PowerInhibitionLease>, String> {
            panic!("injected power-inhibition worker failure");
        }
    }

    /// A failed host-power worker remains auxiliary and cannot request runtime
    /// supervisor shutdown or propagate its task failure into actor ownership.
    #[tokio::test(flavor = "current_thread")]
    async fn power_inhibition_worker_failure_is_nonfatal_to_supervision() {
        let controller = PowerInhibitionController::new(
            Box::new(PanickingPowerInhibitionBackend) as Box<dyn PowerInhibitionBackend>
        );
        let (handle, worker) = power_inhibition_service(controller);
        handle.publish(PowerInhibitionMode::System);

        let report = supervise_async_runtime_services(
            vec![build_power_inhibition_service(worker)],
            std::future::pending(),
        )
        .await
        .unwrap();

        assert!(!report.shutdown_requested);
        assert_eq!(report.services.len(), 1);
        assert_eq!(report.services[0].name, "host-power-inhibition");
        assert_eq!(report.services[0].exit.work_units, 0);
    }

    /// Classified transport closure cannot be blessed by Running, Detached or
    /// Failed intent. Only Stopping/Killed admit a redundant shutdown, retaining
    /// the original transport error kind/cause for every negative control.
    #[test]
    fn owner_shutdown_transport_requires_same_handle_terminal_intent() {
        use crate::host::async_runtime::ShutdownEventAdmission;
        for state in [
            RuntimeLifecycleState::Running,
            RuntimeLifecycleState::Detached,
            RuntimeLifecycleState::Stopping,
            RuntimeLifecycleState::Killed,
            RuntimeLifecycleState::Failed,
        ] {
            let outcome = SessionRuntimeHandle::resolve_owner_shutdown_admission(
                ShutdownEventAdmission::TransportUnavailable(MezError::new(
                    crate::MezErrorKind::Io,
                    "classified closed transport",
                )),
                state,
            );
            if matches!(
                state,
                RuntimeLifecycleState::Stopping | RuntimeLifecycleState::Killed
            ) {
                assert!(outcome.is_ok());
            } else {
                let error = outcome.unwrap_err();
                assert_eq!(error.kind(), crate::MezErrorKind::Io);
                assert!(error.message().contains("classified closed transport"));
            }
        }
    }

    /// Two reusable runtimes must retain independent actors and lifecycle state.
    #[tokio::test(flavor = "current_thread")]
    async fn session_factory_constructs_and_isolates_independent_runtimes() {
        let first = create_test_runtime("first").await;
        let second = create_test_runtime("second").await;
        let first_handle = first.handle();
        let second_handle = second.handle();
        assert_ne!(first_handle.session_id(), second_handle.session_id());

        let first_task = tokio::spawn(first.run(Vec::new(), std::future::pending()));
        let second_task = tokio::spawn(second.run(Vec::new(), std::future::pending()));
        tokio::task::yield_now().await;
        assert_eq!(
            first_handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        assert_eq!(
            second_handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );

        first_handle
            .force_shutdown("test first shutdown")
            .await
            .unwrap();
        let first_completion = tokio::time::timeout(Duration::from_secs(2), first_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            first_completion.service.lifecycle_state(),
            RuntimeLifecycleState::Killed
        );
        assert_eq!(
            second_handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );

        second_handle
            .force_shutdown("test second shutdown")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), second_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    /// Actor shutdown errors must reach actual SessionRuntime completion rather
    /// than being discarded. A prior service failure retains precedence. Both
    /// cases must terminate the original native pane, whose shell-authored PID
    /// is captured before supervision; no fabricated process witness is used.
    #[tokio::test(flavor = "current_thread")]
    async fn session_runtime_reports_shutdown_error_after_native_pane_cleanup() {
        for (stopping, early, reported, initiating_failure) in [
            (false, true, false, false),
            (false, true, false, true),
            (true, false, true, false),
            (true, false, true, true),
            (true, true, true, false),
            (true, true, false, false),
        ] {
            let root = test_root(if initiating_failure {
                "shutdown-cause"
            } else {
                "shutdown-error"
            });
            let pid_path = root.join("pane.pid");
            let mut request =
                test_request("shutdown-error", root.clone(), root.join("control.sock"));
            request.startup = SessionRuntimeStartup::Initial {
                explicit_command: Some(format!(
                    "printf '%s' \"$$\" > {}; exec cat >/dev/null",
                    pid_path.to_string_lossy()
                )),
                start_directory: None,
                environment: None,
            };
            let mut runtime = SessionFactory::create(request).await.unwrap();
            let pid: i32 = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(text) = fs::read_to_string(&pid_path)
                        && let Ok(pid) = text.parse::<i32>()
                    {
                        break pid;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(pid > 0);
            // SAFETY: signal zero only checks the captured owned process; it
            // sends no signal and operates on no pointer or shared memory.
            assert_eq!(
                unsafe { libc::kill(pid, 0) },
                0,
                "owned native pane must initially be live"
            );
            let handle = runtime.handle().actor().clone();
            if reported {
                runtime
                    .actor
                    .as_mut()
                    .unwrap()
                    .seed_mismatched_raw_shutdown_owner_for_tests();
            }
            runtime.services = Some(vec![AsyncRuntimeService::new(
                "early-actor-stop",
                async move {
                    if stopping {
                        handle
                            .admit_owner_shutdown(ShutdownEvent {
                                reason: "fixture stop".into(),
                                force: false,
                                failed: false,
                            })
                            .await?;
                        assert_eq!(
                            handle.lifecycle_state().await?,
                            RuntimeLifecycleState::Stopping
                        );
                    }
                    if early {
                        let result = handle.shutdown().await;
                        assert_eq!(result.is_err(), reported);
                    }
                    if initiating_failure {
                        Err(MezError::invalid_state("initiating service control"))
                    } else {
                        Ok(AsyncRuntimeServiceExit::completed(1))
                    }
                },
            )]);
            // SAFETY: prove replacing unpolled adapters did not already stop
            // the exact owned pane before the completion path under test.
            assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                runtime.run(Vec::new(), std::future::pending()),
            )
            .await
            .unwrap();
            if stopping && early && !reported {
                assert!(result.is_ok(), "proved redundant closure: {result:?}");
            } else {
                let Err(error) = result else {
                    panic!("shutdown failure must reach runtime completion");
                };
                if initiating_failure {
                    assert!(
                        error.message().contains("initiating service control"),
                        "{error}"
                    );
                    assert!(
                        error.message().contains("actor shutdown"),
                        "initiating failure discarded concurrent actor shutdown error: {error}"
                    );
                } else if !reported {
                    assert!(
                        error.message().contains("unavailable")
                            || error.message().contains("closed"),
                        "{error}"
                    );
                }
                if reported {
                    assert!(
                        error
                            .message()
                            .contains("fresh MMP identity ownership changed"),
                        "{error}"
                    );
                }
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    // SAFETY: the same captured process is checked non-mutatingly.
                    if unsafe { libc::kill(pid, 0) } != 0 {
                        assert_eq!(
                            std::io::Error::last_os_error().raw_os_error(),
                            Some(libc::ESRCH)
                        );
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("completion must terminate and reap the original owned pane");
            let _ = fs::remove_dir_all(root);
        }
    }

    /// A listener bind failure after control publication must remove the
    /// already-created control socket before returning the construction error.
    #[tokio::test(flavor = "current_thread")]
    async fn session_factory_rolls_back_partial_socket_publication() {
        let root = test_root("partial-bind");
        let control = root.join("control.sock");
        let request = test_request("partial", root.clone(), control.clone());
        let request = SessionFactoryRequest {
            sockets: SessionSocketPublication {
                message_path: Some(PathBuf::from("relative.sock")),
                ..request.sockets
            },
            ..request
        };

        let error = SessionFactory::create(request).await.unwrap_err();
        assert!(!error.message().is_empty());
        assert!(!control.exists());
        let _ = fs::remove_dir_all(root);
    }

    /// Dropping a ready runtime before supervision starts must remove its live
    /// discovery artifacts instead of leaving a stale socket or registry row.
    #[tokio::test(flavor = "current_thread")]
    async fn session_runtime_drop_cleans_published_artifacts() {
        let root = test_root("drop-cleanup");
        let control = root.join("control.sock");
        let request = test_request("drop-cleanup", root.clone(), control.clone());
        let request = SessionFactoryRequest {
            sockets: SessionSocketPublication {
                publish_control: true,
                publish_registry: true,
                ..request.sockets
            },
            ..request
        };

        let (runtime, native, witnesses) = create_metadata_runtime(request).await;
        let registry = SessionRegistry::new(root.clone(), crate::runtime::current_effective_uid());
        assert!(control.exists());
        assert_eq!(registry.list().unwrap().len(), 1);

        drop(runtime);

        assert!(!control.exists());
        assert!(registry.list().unwrap().is_empty());
        retire_metadata_fixture(native, witnesses).await;
        let _ = fs::remove_dir_all(root);
    }

    /// Initial session startup must use the caller launch directory carried
    /// by the factory request instead of inheriting the persistent host cwd.
    /// The child deliberately writes its observation in two parts, so readiness
    /// requires retaining the complete record rather than reading a prefix.
    #[tokio::test(flavor = "current_thread")]
    async fn session_factory_uses_explicit_initial_launch_directory() {
        let root = test_root("launch-directory");
        let launch_directory = root.join("caller-project");
        fs::create_dir_all(&launch_directory).unwrap();
        let observed = root.join("observed-cwd.txt");
        let mut request = test_request("launch-directory", root.clone(), root.join("control.sock"));
        request.startup = SessionRuntimeStartup::Initial {
            explicit_command: Some(format!(
                "sh -c 'printf \"%s\\n%s\\n%s\\n%s\\n\" \"$PWD\" \"$HOME\" \"$COLUMNS\" \"$LINES\" > \"$1\"; sleep 0.2; printf \"%s\\n\" \"${{CARGO_MANIFEST_DIR-unset}}\" >> \"$1\"; sleep 30' sh {}",
                observed.to_string_lossy()
            )),
            start_directory: Some(launch_directory.clone()),
            environment: Some(vec![
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("HOME".to_string(), root.to_string_lossy().into_owned()),
                ("COLUMNS".to_string(), "101".to_string()),
                ("LINES".to_string(), "37".to_string()),
            ]),
        };

        let (runtime, native, witnesses) = create_metadata_runtime(request).await;
        let observed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(value) = fs::read_to_string(&observed)
                    && value.ends_with('\n')
                    && value.lines().count() >= 5
                {
                    break value;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let lines = observed.lines().collect::<Vec<_>>();
        let launch_directory = launch_directory.canonicalize().unwrap();
        let root = root.canonicalize().unwrap();
        assert_eq!(
            Path::new(lines[0]).canonicalize().unwrap(),
            launch_directory
        );
        assert_eq!(Path::new(lines[1]).canonicalize().unwrap(), root);
        assert_eq!(lines[2..], ["101", "37", "unset"]);

        drop(runtime);
        retire_metadata_fixture(native, witnesses).await;
        let _ = fs::remove_dir_all(root);
    }

    /// X11 policy must prepare the loopback proxy before the first pane starts,
    /// protect its environment from caller overrides, and remove private state
    /// when a ready runtime is dropped before supervision begins.
    #[tokio::test(flavor = "current_thread")]
    async fn session_factory_prepares_protected_x11_environment_before_initial_pane() {
        let root = test_root("x11-initial-environment");
        let observed = root.join("observed-x11.txt");
        let mut request = test_request(
            "x11-initial-environment",
            root.clone(),
            root.join("control.sock"),
        );
        request.config.layers[0].text.push_str(
            "\n[transport.iroh.x11]\nenabled = true\nallow_trusted = false\nmax_connections_per_route = 16\nsetup_timeout_ms = 5000\n",
        );
        request.startup = SessionRuntimeStartup::Initial {
            explicit_command: Some(format!(
                "printf '%s\\n%s\\n' \"$DISPLAY\" \"$XAUTHORITY\" > {}; sleep 30",
                observed.to_string_lossy()
            )),
            start_directory: None,
            environment: Some(vec![
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("HOME".to_string(), root.to_string_lossy().into_owned()),
                ("DISPLAY".to_string(), "remote.invalid:99".to_string()),
                (
                    "XAUTHORITY".to_string(),
                    "/tmp/unsafe-authority".to_string(),
                ),
            ]),
        };

        let (runtime, native, witnesses) = create_metadata_runtime(request).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while fs::read_to_string(&observed).map_or(true, |value| value.lines().count() < 2) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let observed = fs::read_to_string(&observed).unwrap();
        let values = observed.lines().collect::<Vec<_>>();
        assert_eq!(values.len(), 2);
        assert!(values[0].starts_with("127.0.0.1:"), "{observed}");
        assert_ne!(values[0], "remote.invalid:99");
        let authority_path = PathBuf::from(values[1]);
        assert_ne!(authority_path, PathBuf::from("/tmp/unsafe-authority"));
        assert!(authority_path.starts_with(root.join("x11-sessions")));
        assert_eq!(fs::read(&authority_path).unwrap(), Vec::<u8>::new());
        assert_eq!(
            fs::metadata(authority_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&authority_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        drop(runtime);
        assert!(!authority_path.exists());
        assert!(!root.join("x11-sessions").exists());
        retire_metadata_fixture(native, witnesses).await;
        let _ = fs::remove_dir_all(root);
    }

    /// Omitted X11 policy must not allocate proxy artifacts or change the
    /// pane environment of an otherwise ordinary session.
    #[tokio::test(flavor = "current_thread")]
    async fn session_factory_keeps_x11_disabled_sessions_unchanged() {
        let root = test_root("x11-disabled");
        let observed = root.join("observed-x11.txt");
        let mut request = test_request("x11-disabled", root.clone(), root.join("control.sock"));
        request.startup = SessionRuntimeStartup::Initial {
            explicit_command: Some(format!(
                "printf '%s\\n%s\\n' \"${{DISPLAY-unset}}\" \"${{XAUTHORITY-unset}}\" > {}; sleep 30",
                observed.to_string_lossy()
            )),
            start_directory: None,
            environment: Some(vec![
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("HOME".to_string(), root.to_string_lossy().into_owned()),
            ]),
        };

        let (runtime, native, witnesses) = create_metadata_runtime(request).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while fs::read_to_string(&observed).map_or(true, |value| value.lines().count() < 2) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        assert_eq!(fs::read_to_string(&observed).unwrap(), "unset\nunset\n");
        assert!(!root.join("x11-sessions").exists());
        drop(runtime);
        retire_metadata_fixture(native, witnesses).await;
        let _ = fs::remove_dir_all(root);
    }

    /// Restored-session fixture for restored agent-pane startup tests.
    struct RestoredAgentBindingFixture {
        service: RuntimeSessionService,
        payload: Box<SessionSnapshotPayload>,
        transcript_root: PathBuf,
        daemon_environment: Vec<mez_mux::process::RawEnvironmentEntry>,
        bound_pane_id: String,
        unbound_pane_id: String,
    }

    impl RestoredAgentBindingFixture {
        /// Builds one restored session with a single durable pane-to-agent binding.
        ///
        /// The mocked daemon environment carries the ambient environment plus a
        /// daemon-only sentinel so the agent-owned creation boundary is observable
        /// without mutating process-global state.
        fn new(name: &str) -> Self {
            let mut original = Session::new_default(
                ResolvedShell::new(PathBuf::from("/bin/sh"), ShellSource::FallbackBinSh),
                Size::new(80, 24).unwrap(),
            )
            .unwrap();
            let primary = original.attach_primary("primary", true).unwrap();
            original
                .split_active_pane(&primary, mez_mux::layout::SplitDirection::Vertical)
                .unwrap();
            let payload = SessionSnapshotPayload::from_session(&original);
            let restore_input = crate::storage::snapshot::session_restore_input(&payload).unwrap();
            let restored = Session::from_restore_input(
                ResolvedShell::new(PathBuf::from("/bin/sh"), ShellSource::FallbackBinSh),
                restore_input,
            )
            .unwrap();
            let restored_pane_ids = restored
                .windows()
                .iter()
                .flat_map(|window| window.panes().iter().map(|pane| pane.id.to_string()))
                .collect::<Vec<_>>();
            assert_eq!(restored_pane_ids.len(), 2);
            let bound_pane_id = restored_pane_ids[0].clone();
            let unbound_pane_id = restored_pane_ids[1].clone();
            let transcript_root = test_root(&format!("restored-agent-binding-{name}"));
            let mut service = RuntimeSessionService::with_event_log(
                restored,
                transcript_root.join("restored.sock"),
                100,
                10,
                1024,
            )
            .unwrap();
            let transcript_store = AgentTranscriptStore::new(transcript_root.clone());
            let mezzanine_session_id = service.session().id.as_str().to_string();
            transcript_store
                .save_agent_session_metadata(
                    &mezzanine_session_id,
                    &[mez_agent::transcript::AgentSessionMetadata {
                        mezzanine_session_id: mezzanine_session_id.clone(),
                        pane_id: bound_pane_id.clone(),
                        conversation_id: "restored-agent-bound".to_string(),
                        budget_reference: None,
                        native_message_incarnation: None,
                        persistent_subagent_owned: false,
                        primary_display_name: None,
                        steering_recovery: Vec::new(),
                        prompt_cache_lineage_id: "lineage-restored-agent-bound".to_string(),
                        visibility: "visible".to_string(),
                        running_turn_id: None,
                        running_turn_kind: None,
                        transcript_entries: 0,
                        log_level: "normal".to_string(),
                        pane_model_profile: None,
                        pane_model_profile_selection: None,
                        planning_enabled: false,
                        response_style: None,
                        directive: None,
                        routing_enabled: None,
                        root_routing_policy: None,
                        approval_policy: None,
                        pane_permission_preset_override: None,
                        pane_approval_policy_override: None,
                        working_directory: None,
                        project_root: None,
                        context_usage: None,
                        context_usage_snapshot: None,
                        latest_request_usage: None,
                        allowed_actions: None,
                        token_usage: Default::default(),
                        token_usage_by_model: Default::default(),
                        project_token_usage: Vec::new(),
                    }],
                )
                .unwrap();
            service.set_agent_transcript_store(transcript_store);
            let mut daemon_environment = ambient_environment_entries();
            daemon_environment.push(mez_mux::process::RawEnvironmentEntry {
                key: b"MEZ_AGENT_OWNED_DAEMON_SENTINEL".to_vec(),
                value: b"daemon-only".to_vec(),
            });
            service
                .inject_agent_owned_pane_daemon_environment_for_tests(daemon_environment.clone());
            Self {
                service,
                payload: Box::new(payload),
                transcript_root,
                daemon_environment,
                bound_pane_id,
                unbound_pane_id,
            }
        }

        /// Returns the daemon-only variable that pane creation must not forward.
        fn daemon_only_probe(&self) -> mez_mux::process::RawEnvironmentEntry {
            crate::runtime::daemon_only_probe_key_for_tests(
                &self.daemon_environment,
                Path::new("/bin/sh"),
            )
            .expect("the injected daemon environment must expose a daemon-only variable")
        }

        /// Starts the restored session through the private session startup entry point.
        fn start(&mut self, restart_command: Option<&str>) {
            start_session(
                &mut self.service,
                SessionRuntimeStartup::RestoredSnapshot {
                    payload: self.payload.clone(),
                    restart_command: restart_command.map(str::to_string),
                },
            )
            .unwrap();
        }

        /// Terminates restored panes and removes the fixture transcript root.
        fn cleanup(mut self) {
            self.service.terminate_all_pane_processes().unwrap();
            let _ = fs::remove_dir_all(&self.transcript_root);
        }
    }

    /// The production Initial startup path must withhold a broken conversation
    /// without losing the original binding or preventing a healthy restore.
    #[test]
    fn initial_startup_withholds_missing_required_conversation_archive() {
        assert_initial_startup_withholds_required_archive(None);
    }

    #[test]
    fn initial_startup_withholds_malformed_required_conversation_archive() {
        assert_initial_startup_withholds_required_archive(Some(b"fixture torn row"));
    }

    #[test]
    fn initial_startup_retains_receipt_that_cannot_complete_required_history() {
        assert_initial_startup_receipt_coverage(3, false);
    }

    #[test]
    fn initial_startup_recovers_receipt_that_completes_required_history() {
        assert_initial_startup_receipt_coverage(2, false);
    }

    /// A receipt that survived acknowledgement cannot recreate a committed
    /// row whose RAW bytes were subsequently lost. The sibling still starts.
    #[test]
    fn initial_startup_refuses_receipt_for_missing_committed_row() {
        assert_initial_startup_receipt_coverage(2, true);
    }

    fn assert_initial_startup_receipt_coverage(required: u64, committed_loss: bool) {
        assert_initial_startup_receipt_evidence(required, committed_loss, false, false);
    }

    /// Even when placement and summary are lost too, the orphan fingerprint
    /// precludes rebuilding the committed row at startup or by operator retry.
    #[test]
    fn initial_startup_refuses_receipt_for_missing_row_with_orphan_fingerprint() {
        assert_initial_startup_receipt_evidence(2, true, true, false);
    }

    /// The receipt matches its own row but must not settle when an earlier
    /// committed row has diverged from its original fingerprint.
    #[test]
    fn initial_startup_refuses_duplicate_receipt_over_divergent_history() {
        assert_initial_startup_receipt_evidence(2, true, false, true);
    }

    /// A settled receipt does not waive the durable row fingerprint. Refuse
    /// startup and direct resume without disturbing the healthy sibling, then
    /// allow resume only after the original bytes are restored and revalidated.
    #[test]
    fn initial_startup_refuses_divergent_history_without_receipts() {
        assert_initial_startup_refuses_divergent_history_without_receipts(2);
    }

    /// A zero-count checkpoint permits absent RAW, not contradictory evidence
    /// in rows that became durable after the checkpoint was taken.
    #[test]
    fn initial_startup_checks_existing_archive_at_zero_checkpoint_frontier() {
        assert_initial_startup_refuses_divergent_history_without_receipts(0);
    }

    fn assert_initial_startup_refuses_divergent_history_without_receipts(required: u64) {
        let mut fixture = RestoredAgentBindingFixture::new("initial-no-receipt-divergence");
        let store = AgentTranscriptStore::new(fixture.transcript_root.clone());
        let owner = fixture.service.session().id.as_str().to_owned();
        let mut records = store.load_agent_session_metadata(&owner).unwrap();
        let cid = records[0].conversation_id.clone();
        records[0].transcript_entries = required;
        let mut sibling = records[0].clone();
        sibling.pane_id.clone_from(&fixture.unbound_pane_id);
        sibling.conversation_id = "no-receipt-healthy".into();
        sibling.prompt_cache_lineage_id = "no-receipt-healthy-lineage".into();
        sibling.transcript_entries = 1;
        let healthy = sibling.conversation_id.clone();
        records.push(sibling);
        store.save_agent_session_metadata(&owner, &records).unwrap();
        let row = |sequence| mez_agent::TranscriptEntry {
            conversation_id: cid.clone(),
            sequence,
            created_at_unix_seconds: sequence,
            role: mez_agent::TranscriptRole::Assistant,
            turn_id: "original-turn".into(),
            agent_id: format!("agent-{}", fixture.bound_pane_id),
            pane_id: fixture.bound_pane_id.clone(),
            content: format!("original response {sequence}"),
        };
        let batch =
            mez_transcript_store::TranscriptAppendBatch::owned_rows(vec![row(1), row(2)]).unwrap();
        store.commit_accounted_transcript_batch(&batch, 1).unwrap();
        let mut healthy_row = row(1);
        healthy_row.conversation_id.clone_from(&healthy);
        healthy_row.pane_id.clone_from(&fixture.unbound_pane_id);
        healthy_row.agent_id = format!("agent-{}", fixture.unbound_pane_id);
        store.append(&healthy_row).unwrap();
        assert!(!store.has_unsettled_append_receipts(&cid).unwrap());
        let archive = store.transcript_path(&cid).unwrap();
        let original = fs::read_to_string(&archive).unwrap();
        let changed = original.replacen("original response 1", "Original response 1", 1);
        assert_ne!(original, changed);
        let placement = fixture
            .transcript_root
            .join(&cid)
            .join("row-origins.sqlite3");
        let original_placement = fs::read(&placement).unwrap();
        fs::write(&archive, &changed).unwrap();
        assert!(store.lock_resume_replay_snapshot(&cid, true).is_err());
        start_session(
            &mut fixture.service,
            SessionRuntimeStartup::Initial {
                explicit_command: Some("cat >/dev/null".into()),
                start_directory: None,
                environment: None,
            },
        )
        .unwrap();
        assert!(
            fixture
                .service
                .agent_shell_store()
                .get(&fixture.bound_pane_id)
                .is_none_or(|binding| binding.session_id != cid)
        );
        assert_eq!(
            fixture
                .service
                .agent_shell_store()
                .get(&fixture.unbound_pane_id)
                .unwrap()
                .session_id,
            healthy
        );
        assert!(fixture.service.pending_agent_provider_tasks().is_empty());
        assert!(store.startup_refusal_is_retained(&cid).unwrap());
        assert_eq!(fs::read_to_string(&archive).unwrap(), changed);
        assert_eq!(fs::read(&placement).unwrap(), original_placement);
        assert!(!store.has_unsettled_append_receipts(&cid).unwrap());
        let checkpoint = store.agent_session_metadata_checkpoint_file(&owner);
        let backup = fs::read_dir(checkpoint.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("startup-refusal-")
            })
            .unwrap();
        let digest = backup
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .rsplit('-')
            .next()
            .unwrap();
        assert!(
            store
                .revalidate_refused_conversation(&owner, &cid, digest)
                .is_err()
        );
        fs::write(&archive, original).unwrap();
        assert!(store.lock_resume_replay_snapshot(&cid, true).is_err());
        assert_eq!(
            store
                .revalidate_refused_conversation(&owner, &cid, digest)
                .unwrap(),
            required
        );
        assert_eq!(
            store
                .lock_resume_replay_snapshot(&cid, true)
                .unwrap()
                .position
                .logical_high_water,
            2
        );
        fixture.cleanup();
    }

    fn assert_initial_startup_receipt_evidence(
        required: u64,
        committed_loss: bool,
        orphan: bool,
        divergent: bool,
    ) {
        let mut fixture = RestoredAgentBindingFixture::new("initial-receipt-coverage");
        let store = AgentTranscriptStore::new(fixture.transcript_root.clone());
        let session_id = fixture.service.session().id.as_str().to_owned();
        let mut records = store.load_agent_session_metadata(&session_id).unwrap();
        records[0].transcript_entries = required;
        let conversation = records[0].conversation_id.clone();
        let mut sibling = records[0].clone();
        sibling.pane_id.clone_from(&fixture.unbound_pane_id);
        sibling.conversation_id = "initial-receipt-sibling".into();
        sibling.prompt_cache_lineage_id = "initial-receipt-sibling-lineage".into();
        sibling.transcript_entries = 1;
        let healthy_id = sibling.conversation_id.clone();
        records.push(sibling);
        store
            .save_agent_session_metadata(&session_id, &records)
            .unwrap();
        assert_eq!(
            store.load_agent_session_metadata(&session_id).unwrap()[0].transcript_entries,
            required
        );
        let first = mez_agent::TranscriptEntry {
            conversation_id: conversation.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::TranscriptRole::User,
            turn_id: "prior-turn".into(),
            agent_id: format!("agent-{}", fixture.bound_pane_id),
            pane_id: fixture.bound_pane_id.clone(),
            content: "original durable row".into(),
        };
        let mut pending = first.clone();
        pending.sequence = 2;
        pending.content = "original accepted row".into();
        let mut sibling_row = first.clone();
        sibling_row.conversation_id.clone_from(&healthy_id);
        sibling_row.pane_id.clone_from(&fixture.unbound_pane_id);
        sibling_row.agent_id = format!("agent-{}", fixture.unbound_pane_id);
        if divergent {
            let initial =
                mez_transcript_store::TranscriptAppendBatch::owned_rows(vec![first.clone()])
                    .unwrap();
            store
                .commit_accounted_transcript_batch(&initial, 1)
                .unwrap();
        } else {
            store.append(&first).unwrap();
        }
        store.append(&sibling_row).unwrap();
        if committed_loss {
            use mez_transcript_store::TranscriptAppendBatch;
            let archive = store.transcript_path(&conversation).unwrap();
            let retained = fs::read(&archive).unwrap();
            let batch = TranscriptAppendBatch::owned_rows(vec![pending.clone()]).unwrap();
            store.accept_transcript_append_receipt(&batch, 1).unwrap();
            let dir = fixture.transcript_root.join(".append-receipts");
            let receipt = fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
            let original = fs::read(&receipt).unwrap();
            store.commit_accounted_transcript_batch(&batch, 1).unwrap();
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(receipt)
                .unwrap()
                .write_all(&original)
                .unwrap();
            let raw = store.transcript_path(&conversation).unwrap();
            if divergent {
                let text = fs::read_to_string(&raw).unwrap();
                let changed = text.replace("original durable row", "Original durable row");
                assert_ne!(changed, text);
                fs::write(raw, changed).unwrap();
            } else {
                fs::write(raw, retained).unwrap();
            }
            if orphan {
                let dir = fixture.transcript_root.join(&conversation);
                let db = rusqlite::Connection::open(dir.join("row-origins.sqlite3")).unwrap();
                assert_eq!(
                    db.execute("DELETE FROM origins WHERE sequence='2'", [])
                        .unwrap(),
                    1
                );
                let fingerprint: String = db
                    .query_row(
                        "SELECT digest FROM row_digests WHERE sequence='2'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert!(!fingerprint.is_empty());
                fs::remove_file(dir.join("summary.json")).unwrap();
            }
        } else {
            store
                .accept_append_receipt(std::slice::from_ref(&pending), 1)
                .unwrap();
        }
        let receipt_dir = fixture.transcript_root.join(".append-receipts");
        let receipt = fs::read_dir(receipt_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let receipt_before = fs::read(&receipt).unwrap();
        let archive = store.transcript_path(&conversation).unwrap();
        let raw_before = fs::read(&archive).unwrap();
        let placement = fixture
            .transcript_root
            .join(&conversation)
            .join("row-origins.sqlite3");
        let placement_before = orphan.then(|| fs::read(&placement).unwrap());
        let started = start_session(
            &mut fixture.service,
            SessionRuntimeStartup::Initial {
                explicit_command: Some("cat >/dev/null".into()),
                start_directory: None,
                environment: None,
            },
        );
        let installed = fixture
            .service
            .agent_shell_store()
            .get(&fixture.bound_pane_id)
            .filter(|session| session.session_id == conversation)
            .map(|session| (session.session_id.clone(), session.transcript_entries));
        let sibling_restored = fixture
            .service
            .agent_shell_store()
            .get(&fixture.unbound_pane_id)
            .is_some_and(|session| {
                session.session_id == healthy_id && session.transcript_entries == 1
            });
        let refusal = store.startup_refusal_is_retained(&conversation).unwrap();
        let raw_unchanged = fs::read(&archive).unwrap() == raw_before;
        let receipt_after = fs::read(&receipt);
        let rows = store.inspect(&conversation).unwrap();
        let no_provider_work = fixture.service.pending_agent_provider_tasks().is_empty();
        if let Some(placement_before) = placement_before {
            let checkpoint = store.agent_session_metadata_checkpoint_file(&session_id);
            let backup = fs::read_dir(checkpoint.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("startup-refusal-")
                })
                .unwrap();
            let digest = backup
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .rsplit('-')
                .next()
                .unwrap();
            let error = store
                .revalidate_refused_conversation(&session_id, &conversation, digest)
                .unwrap_err();
            assert!(
                error.to_string().contains("committed row identity"),
                "{error}"
            );
            assert_eq!(fs::read(&archive).unwrap(), raw_before);
            assert_eq!(fs::read(&receipt).unwrap(), receipt_before);
            assert_eq!(fs::read(&placement).unwrap(), placement_before);
        }
        fixture.cleanup();
        started.unwrap();
        if required == 2 && !committed_loss {
            assert_eq!(installed, Some((conversation, 2)));
            assert_eq!(rows, [first, pending]);
            assert_eq!(
                receipt_after.unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
            assert!(!refusal);
        } else {
            assert!(
                raw_unchanged,
                "insufficient recovery must not write accepted rows"
            );
            assert_eq!(receipt_after.unwrap(), receipt_before);
            assert!(installed.is_none() && refusal);
        }
        assert!(sibling_restored && no_provider_work);
    }

    #[test]
    fn initial_startup_propagates_shared_refusal_namespace_failure() {
        let mut fixture = RestoredAgentBindingFixture::new("initial-refusal-namespace");
        let store = AgentTranscriptStore::new(fixture.transcript_root.clone());
        let session_id = fixture.service.session().id.as_str().to_owned();
        let checkpoint = store.agent_session_metadata_checkpoint_file(&session_id);
        let original_checkpoint = fs::read(&checkpoint).unwrap();
        let namespace = fixture.transcript_root.join(".startup-refusals-v1");
        fs::write(&namespace, b"not a directory").unwrap();

        let started = start_session(
            &mut fixture.service,
            SessionRuntimeStartup::Initial {
                explicit_command: Some("cat >/dev/null".into()),
                start_directory: None,
                environment: None,
            },
        );
        let unpublished = !fs::read_dir(checkpoint.parent().unwrap())
            .unwrap()
            .any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("startup-refusal-")
            });
        let preserved = fs::read(&checkpoint).unwrap() == original_checkpoint
            && fs::read(&namespace).unwrap() == b"not a directory";
        let not_installed = fixture
            .service
            .agent_shell_store()
            .get(&fixture.bound_pane_id)
            .is_none();
        fixture.cleanup();
        assert_eq!(
            started.unwrap_err().io_kind(),
            Some(std::io::ErrorKind::NotADirectory)
        );
        assert!(unpublished && preserved && not_installed);
    }

    fn assert_initial_startup_withholds_required_archive(raw: Option<&[u8]>) {
        let mut fixture = RestoredAgentBindingFixture::new("initial-broken-history");
        let store = AgentTranscriptStore::new(fixture.transcript_root.clone());
        let session_id = fixture.service.session().id.as_str().to_owned();
        let mut records = store.load_agent_session_metadata(&session_id).unwrap();
        records[0].transcript_entries = 1;
        let missing = records[0].conversation_id.clone();
        let mut sibling = records[0].clone();
        sibling.pane_id.clone_from(&fixture.unbound_pane_id);
        sibling.conversation_id = "initial-healthy-conversation".into();
        sibling.prompt_cache_lineage_id = "initial-healthy-lineage".into();
        let healthy = sibling.conversation_id.clone();
        records.push(sibling);
        store
            .save_agent_session_metadata(&session_id, &records)
            .unwrap();
        store
            .append(&mez_agent::TranscriptEntry {
                conversation_id: healthy.clone(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: mez_agent::TranscriptRole::User,
                turn_id: "prior-turn".into(),
                agent_id: format!("agent-{}", fixture.unbound_pane_id),
                pane_id: fixture.unbound_pane_id.clone(),
                content: "healthy retained prompt".into(),
            })
            .unwrap();
        let checkpoint = store.agent_session_metadata_checkpoint_file(&session_id);
        let original_checkpoint = fs::read(&checkpoint).unwrap();
        let archive = store.transcript_path(&missing).unwrap();
        if let Some(raw) = raw {
            fs::create_dir_all(archive.parent().unwrap()).unwrap();
            fs::write(&archive, raw).unwrap();
        }
        let started = start_session(
            &mut fixture.service,
            SessionRuntimeStartup::Initial {
                explicit_command: Some("cat >/dev/null".into()),
                start_directory: None,
                environment: None,
            },
        );
        let withheld = fixture
            .service
            .agent_shell_store()
            .get(&fixture.bound_pane_id)
            .is_none_or(|session| session.session_id != missing);
        let restored = fixture
            .service
            .agent_shell_store()
            .get(&fixture.unbound_pane_id)
            .is_some_and(|session| {
                session.session_id == healthy && session.transcript_entries == 1
            });
        let refused = store.startup_refusal_is_retained(&missing).unwrap();
        let backup = fs::read_dir(checkpoint.parent().unwrap())
            .unwrap()
            .find_map(|entry| {
                let entry = entry.unwrap();
                (entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("startup-refusal-")
                    && fs::read(entry.path()).unwrap() == original_checkpoint)
                    .then(|| entry.path())
            });
        let replayed = fixture
            .service
            .event_log()
            .unwrap()
            .replay_for(&crate::protocol::event::EventAudience::AllPrimaries);
        let notices = replayed
            .iter()
            .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
            .filter(|event| event["kind"] == "transcript_startup_recovery_refused")
            .collect::<Vec<_>>();
        let source_unchanged = match raw {
            Some(raw) => fs::read(&archive).is_ok_and(|bytes| bytes == raw),
            None => !archive.exists(),
        };
        let no_provider_work = fixture.service.pending_agent_provider_tasks().is_empty();
        fixture.cleanup();
        started.unwrap();
        assert!(withheld, "the refused binding must not install");
        assert!(restored, "the healthy sibling must restore");
        assert!(refused, "the refused source must retain a durable hold");
        let backup = backup.expect("the original checkpoint must be preserved");
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0]["conversation_id"], missing);
        assert_eq!(notices[0]["metadata_backup"].as_str(), backup.to_str());
        let detail = notices[0]["detail"].as_str().unwrap();
        let reason = if raw.is_some() {
            "malformed"
        } else {
            "missing"
        };
        assert!(detail.contains("was not restored") && detail.contains(reason));
        assert!(!detail.contains("fixture torn row"));
        assert!(
            source_unchanged,
            "startup must not reconstruct or rewrite the archive"
        );
        assert!(no_provider_work, "startup must not replay work");
    }

    /// Reads one restored pane root process's exec-time environment.
    ///
    /// Host metadata can briefly lag a freshly spawned child, so the read retries
    /// without mutating process-global state or serializing tests.
    fn restored_pane_root_environment(
        service: &mut RuntimeSessionService,
        pane_id: &str,
    ) -> Vec<mez_mux::process::RawEnvironmentEntry> {
        let process = service
            .take_running_pane_process_for_adapter(pane_id)
            .expect("a restored pane process should be adapter-takeable");
        for _ in 0..200 {
            if let Some(environment) = process.environment()
                && !environment.is_empty()
            {
                service
                    .restore_running_pane_process_from_adapter(pane_id, process)
                    .expect("return the same restored native owner after observation");
                return environment;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the restored pane root process did not expose an exec-time environment");
    }

    /// Returns true when one raw environment snapshot forwards an exact key.
    fn environment_forwards_key(
        environment: &[mez_mux::process::RawEnvironmentEntry],
        key: &[u8],
    ) -> bool {
        environment.iter().any(|entry| entry.key == key)
    }

    /// Captures the ambient Mezzanine process environment as raw entries.
    ///
    /// Restored-pane tests install this snapshot as the daemon environment so the
    /// agent-owned creation boundary is observable without mutating process-global
    /// state.
    fn ambient_environment_entries() -> Vec<mez_mux::process::RawEnvironmentEntry> {
        use std::os::unix::ffi::OsStringExt;

        std::env::vars_os()
            .map(|(key, value)| mez_mux::process::RawEnvironmentEntry {
                key: key.into_vec(),
                value: value.into_vec(),
            })
            .collect()
    }

    /// Verifies restored snapshot startup restores durable agent bindings before
    /// pane processes are restarted.
    ///
    /// Reverting the restore ordering leaves the bound pane without its durable
    /// binding at restart time, so it is re-created as a user shell: it owns no
    /// mode-specific startup owner and it keeps inheriting the daemon
    /// environment. Both ordering-sensitive facts below, the startup owner and
    /// the probe comparison against the injected daemon slice, fail under that
    /// reversion.
    #[test]
    fn restored_snapshot_startup_restores_agent_bindings_before_restarting_pane_processes() {
        let mut fixture = RestoredAgentBindingFixture::new("restore-order");
        let probe = fixture.daemon_only_probe();
        fixture.start(None);

        assert_eq!(
            fixture
                .service
                .runtime_agent_surface_startup_phase_for_tests(&fixture.bound_pane_id),
            Some("ready"),
            "host snapshot restore must validate the bound native pane before startup completes"
        );

        assert!(
            fixture
                .service
                .runtime_agent_surface_startup_phase_for_tests(&fixture.bound_pane_id)
                .is_some(),
            "the bound restored pane must own its durable mode-specific startup owner"
        );
        assert_eq!(
            fixture
                .service
                .runtime_agent_surface_startup_phase_for_tests(&fixture.unbound_pane_id),
            None,
            "a restored pane without a durable binding must not own a startup surface"
        );

        let unbound_environment =
            restored_pane_root_environment(&mut fixture.service, &fixture.unbound_pane_id);
        let bound_environment =
            restored_pane_root_environment(&mut fixture.service, &fixture.bound_pane_id);

        assert!(
            environment_forwards_key(&unbound_environment, &probe.key),
            "an unbound restored pane must keep inheriting the daemon environment"
        );
        assert!(
            !environment_forwards_key(&bound_environment, &probe.key),
            "daemon-only {} must not reach a bound restored pane root",
            String::from_utf8_lossy(&probe.key)
        );
        assert!(
            environment_forwards_key(&bound_environment, b"PATH"),
            "the bound restored pane root must still receive a working PATH"
        );

        fixture.cleanup();
    }

    /// Verifies a restored agent-owned pane in pane shell mode keeps its managed
    /// admission pending instead of adopting a ready startup it never earned.
    ///
    /// The durable binding selects only the creation path. Pane mode therefore
    /// still waits for the authenticated managed admission handshake: the owner
    /// stays admitting, the pane bootstrap stays pending, environment authority
    /// stays uncertified, and the scheduler stays fenced.
    #[test]
    fn runtime_restored_agent_pane_mode_restart_keeps_managed_admission_pending() {
        let mut fixture = RestoredAgentBindingFixture::new("pane-mode-admission");
        fixture
            .service
            .replace_config_layers(vec![ConfigLayer {
                name: "restored-pane-mode-admission".to_string(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: "[agents]\nshell_mode = \"pane\"\n".to_string(),
            }])
            .unwrap();
        assert_eq!(
            fixture.service.agent_default_shell_mode().name(),
            "pane",
            "the pane-mode admission fixture must select pane shell mode"
        );
        fixture.start(None);

        assert_eq!(
            fixture
                .service
                .runtime_agent_surface_startup_phase_for_tests(&fixture.bound_pane_id),
            Some("managed-admitting"),
            "a restored pane-mode startup must wait for authenticated admission"
        );
        assert!(
            fixture
                .service
                .pane_bootstrap_is_pending_for_tests(&fixture.bound_pane_id),
            "pane-mode restore must keep the pane bootstrap pending"
        );
        assert!(
            !fixture
                .service
                .pane_environment_authority_is_certified_for_tests(&fixture.bound_pane_id),
            "bootstrap authority must stay uncertified before admission"
        );
        assert!(
            !fixture
                .service
                .agent_surface_allows_scheduler_start(&fixture.bound_pane_id)
        );
        assert_eq!(
            fixture
                .service
                .recover_expired_runtime_agent_surface_startups(
                    crate::runtime::current_unix_millis()
                )
                .unwrap(),
            0,
            "a fresh admission owner must not expire before its timeout"
        );

        fixture.cleanup();
    }

    /// A refused binding must not prevent the daemon from answering control
    /// requests or restoring an independent interrupted conversation.
    #[tokio::test(flavor = "current_thread")]
    async fn initial_session_startup_serves_control_with_refused_history() {
        assert_initial_startup_serves_control_with_refused_history(
            true,
            b"torn private fixture row",
        )
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initial_session_cold_catalog_serves_control_with_refused_history() {
        assert_initial_startup_serves_control_with_refused_history(
            false,
            b"torn private fixture row",
        )
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initial_session_cold_catalog_serves_control_with_invalid_utf8() {
        assert_initial_startup_serves_control_with_refused_history(false, b"\xff\n").await;
    }

    /// A torn derived summary is omitted from a cold import, not declared a
    /// refusal ahead of its exact receipt. Both original bindings can hydrate
    /// after the ordinary writer repairs the interrupted batch.
    #[test]
    fn initial_startup_cold_catalog_defers_torn_summary_to_receipt_owner() {
        let mut fixture = RestoredAgentBindingFixture::new("cold-torn-summary");
        let store = AgentTranscriptStore::new(&fixture.transcript_root);
        let owner = fixture.service.session().id.to_string();
        let mut records = store.load_agent_session_metadata(&owner).unwrap();
        let cid = records[0].conversation_id.clone();
        records[0].transcript_entries = 2;
        let mut sibling = records[0].clone();
        sibling.conversation_id = "cold-summary-sibling".into();
        sibling.prompt_cache_lineage_id = "cold-summary-sibling-lineage".into();
        sibling.pane_id.clone_from(&fixture.unbound_pane_id);
        sibling.transcript_entries = 1;
        let healthy = sibling.conversation_id.clone();
        records.push(sibling);
        store.save_agent_session_metadata(&owner, &records).unwrap();
        let row = |conversation_id: String, pane_id: String, sequence| mez_agent::TranscriptEntry {
            conversation_id,
            sequence,
            created_at_unix_seconds: sequence,
            role: mez_agent::TranscriptRole::Assistant,
            turn_id: "prior-turn".into(),
            agent_id: format!("agent-{pane_id}"),
            pane_id,
            content: format!("original row {sequence}"),
        };
        store
            .append(&row(healthy.clone(), fixture.unbound_pane_id.clone(), 1))
            .unwrap();
        let batch = mez_transcript_store::TranscriptAppendBatch::owned_rows(
            (1..=2)
                .map(|seq| row(cid.clone(), fixture.bound_pane_id.clone(), seq))
                .collect(),
        )
        .unwrap();
        store.fail_transcript_append_after_first();
        assert!(store.commit_accounted_transcript_batch(&batch, 1).is_err());
        let summary = store
            .transcript_path(&cid)
            .unwrap()
            .with_file_name("summary.json");
        fs::write(&summary, b"{\"version\":").unwrap();
        assert!(!store.catalog_status().migration_complete);
        let cold = AgentTranscriptStore::new(&fixture.transcript_root);
        let eligible = [cid.as_str(), healthy.as_str()].into_iter().collect();
        let refusals = cold.initialize_for_initial_startup(100, &eligible).unwrap();
        assert!(refusals.is_empty());
        assert!(!cold.catalog_status().migration_complete);
        assert_eq!(fs::read(&summary).unwrap(), b"{\"version\":");
        fixture.service.set_agent_transcript_store(cold.clone());
        assert_eq!(
            fixture
                .service
                .restore_agent_sessions_for_initial_startup(Some(records), refusals)
                .unwrap(),
            2
        );
        assert_eq!(cold.inspect(&cid).unwrap(), batch.entries());
        assert_eq!(cold.summary(&cid).unwrap().unwrap().entries, 2);
        assert!(!cold.has_unsettled_append_receipts(&cid).unwrap());
        assert!(!cold.startup_refusal_is_retained(&cid).unwrap());
        assert_eq!(
            fixture
                .service
                .agent_shell_store()
                .get(&fixture.unbound_pane_id)
                .unwrap()
                .session_id,
            healthy
        );
        assert!(fixture.service.pending_agent_provider_tasks().is_empty());
        fixture.cleanup();
    }

    async fn assert_initial_startup_serves_control_with_refused_history(
        warm_catalog: bool,
        refused_raw: &[u8],
    ) {
        let seed = RestoredAgentBindingFixture::new("initial-control-seed");
        let seed_store = AgentTranscriptStore::new(seed.transcript_root.clone());
        let mut records = seed_store
            .load_agent_session_metadata(seed.service.session().id.as_str())
            .unwrap();
        let restore_input = crate::storage::snapshot::session_restore_input(&seed.payload).unwrap();
        let mut session = Session::from_restore_input(
            ResolvedShell::new(PathBuf::from("/bin/sh"), ShellSource::FallbackBinSh),
            restore_input,
        )
        .unwrap();
        let healthy_pane = seed.unbound_pane_id.clone();
        let refused_pane = seed.bound_pane_id.clone();
        seed.cleanup();

        let root = test_root("initial-control-ready");
        let control = root.join("control.sock");
        let mut request = test_request("initial-control", root.clone(), control.clone());
        session.id = request.session.id.clone();
        session.name.clone_from(&request.session.name);
        request.session = session;
        request.sockets.publish_control = true;
        let store = AgentTranscriptStore::under_config_root(&root);
        if warm_catalog {
            store.initialize(request.created_at_unix_seconds).unwrap();
        }
        let id = request.session.id.to_string();

        let refused = &mut records[0];
        refused.mezzanine_session_id.clone_from(&id);
        refused.transcript_entries = 1;
        let refused_cid = refused.conversation_id.clone();
        let mut healthy = refused.clone();
        healthy.pane_id.clone_from(&healthy_pane);
        healthy.conversation_id = "initial-control-healthy".into();
        healthy.prompt_cache_lineage_id = "initial-control-healthy-lineage".into();
        healthy.running_turn_id = Some("interrupted-workflow".into());
        healthy.running_turn_kind = Some("routed-workflow".into());
        let row = mez_agent::TranscriptEntry {
            conversation_id: healthy.conversation_id.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::TranscriptRole::User,
            turn_id: healthy.running_turn_id.clone().unwrap(),
            agent_id: format!("agent-{healthy_pane}"),
            pane_id: healthy_pane.clone(),
            // Escaping makes the encoded row larger than the restart tail budget.
            content: "\\".repeat(1024 * 1024 + 1),
        };
        records.push(healthy);
        store.save_agent_session_metadata(&id, &records).unwrap();
        store.append(&row).unwrap();
        let healthy_archive = store.transcript_path(&row.conversation_id).unwrap();
        assert!(fs::metadata(healthy_archive).unwrap().len() > 2 * 1024 * 1024);
        let archive = store.transcript_path(&refused_cid).unwrap();
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        fs::write(&archive, refused_raw).unwrap();
        assert_eq!(store.catalog_status().migration_complete, warm_catalog);

        let (runtime, native, witnesses) = create_metadata_runtime(request).await;
        let witnessed_child = !witnesses.is_empty();
        let handle = runtime.handle();
        let task = tokio::spawn(runtime.run(Vec::new(), std::future::pending()));
        let reply = tokio::time::timeout(Duration::from_secs(5), async {
            let mut stream = tokio::net::UnixStream::connect(&control).await.unwrap();
            mez_client::control_exchange::write_async_control_body(
                &mut stream,
                r#"{"jsonrpc":"2.0","id":"startup-ready","method":"control/initialize","params":{"client_name":"primary","requested_version":2,"requested_role":"primary","client":{"name":"primary","interactive":true,"terminal":{"columns":80,"rows":24,"term":"xterm-256color"}},"authentication":{"mechanism":"peer_credentials"}}}"#,
            )
            .await
            .unwrap();
            mez_client::control_exchange::read_async_control_response_frames(
                &mut stream,
                1024 * 1024,
                1,
            )
            .await
            .unwrap()
        })
        .await;
        handle
            .force_shutdown("startup readiness fixture complete")
            .await
            .unwrap();
        let completion = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        retire_metadata_fixture(native, witnesses).await;
        assert!(
            witnessed_child,
            "startup must spawn an observable native child"
        );

        let bytes = reply.expect("live listener must answer the initialization request");
        let (body, _) = crate::control::decode_control_frame(&bytes, 1024 * 1024).unwrap();
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["id"], "startup-ready");
        assert!(response.get("result").is_some(), "{body}");
        assert!(
            completion
                .service
                .agent_shell_store()
                .get(&refused_pane)
                .is_none_or(|session| session.session_id != refused_cid)
        );
        assert!(
            completion
                .service
                .agent_shell_store()
                .get(&healthy_pane)
                .is_some_and(|session| session.session_id == row.conversation_id)
        );
        assert!(completion.service.pending_agent_provider_tasks().is_empty());
        assert!(store.startup_refusal_is_retained(&refused_cid).unwrap());
        assert_eq!(fs::read(archive).unwrap(), refused_raw);
        if !warm_catalog {
            assert!(!store.catalog_status().migration_complete);
            assert!(store.catalog_saved_session(&refused_cid).unwrap().is_none());
            assert!(store.rebuild_catalog(101).is_err());
        }
        let restored = store.inspect(&row.conversation_id).unwrap();
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0], row);
        assert_eq!(restored[1].sequence, 2);
        assert_eq!(restored[1].role, mez_agent::TranscriptRole::System);
        assert_eq!(restored[1].turn_id, row.turn_id);
        assert!(
            restored[1]
                .content
                .contains("interrupted by runtime restart")
        );
        assert!(!control.exists());
        fs::remove_dir_all(root).unwrap();
    }

    /// Initial daemon startup imports the exact legacy bracket incident only
    /// after preserving its source, then reaches a live Unix control socket.
    /// The foreign binding is not inherited by the newly created session and
    /// neither old global metadata nor any older staging inode is rewritten.
    #[tokio::test(flavor = "current_thread")]
    async fn initial_session_startup_recovers_legacy_metadata_fragment_before_connections() {
        let seed = RestoredAgentBindingFixture::new("initial-fragment-source");
        let seed_store = AgentTranscriptStore::new(seed.transcript_root.clone());
        let checkpoint =
            seed_store.agent_session_metadata_checkpoint_file(seed.service.session().id.as_str());
        let envelope: serde_json::Value =
            serde_json::from_slice(&fs::read(checkpoint).unwrap()).unwrap();
        let mut legacy = envelope["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| format!("{}\n", row.as_str().unwrap()))
            .collect::<String>();
        legacy.push_str("]\n");
        seed.cleanup();
        let root = test_root("initial-fragment-ready");
        let store = AgentTranscriptStore::under_config_root(&root);
        fs::create_dir_all(store.root()).unwrap();
        fs::write(store.agent_session_metadata_file(), &legacy).unwrap();
        let control = root.join("control.sock");
        let mut request = test_request("initial-fragment", root.clone(), control.clone());
        let id = request.session.id.to_string();
        request.sockets.publish_control = true;
        let (runtime, native, witnesses) = create_metadata_runtime(request).await;
        let connection = tokio::net::UnixStream::connect(&control).await.unwrap();
        assert!(store.load_agent_session_metadata(&id).unwrap().is_empty());
        let notice = store
            .agent_session_metadata_recovery_notice(&id)
            .unwrap()
            .unwrap();
        assert!(notice.contains("line 2") && notice.contains("legacy file left unchanged"));
        assert_eq!(
            fs::read(store.agent_session_metadata_file()).unwrap(),
            legacy.as_bytes()
        );
        drop(connection);
        drop(runtime);
        assert!(!control.exists());
        retire_metadata_fixture(native, witnesses).await;
        let _ = fs::remove_dir_all(root);
    }

    /// Verifies restored snapshot startup degrades instead of failing when the
    /// durable agent session metadata is malformed.
    ///
    /// Snapshot resume must never block daemon startup on a corrupt binding
    /// store. The runtime reports one diagnostic and restarts the restored panes
    /// on the user-shell creation path, so both pane roots keep the user
    /// environment and every pane still becomes live.
    #[test]
    fn restored_snapshot_startup_degrades_when_agent_session_metadata_is_malformed() {
        let mut fixture = RestoredAgentBindingFixture::new("malformed-metadata");
        let probe = fixture.daemon_only_probe();
        let metadata_path = AgentTranscriptStore::new(fixture.transcript_root.clone())
            .agent_session_metadata_checkpoint_file(fixture.service.session().id.as_str());
        let mut contents = fs::read_to_string(&metadata_path).unwrap();
        contents.push_str("malformed-agent-session-record\n");
        fs::write(&metadata_path, contents).unwrap();

        fixture.start(None);

        assert!(
            fixture
                .service
                .agent_shell_store()
                .get(&fixture.bound_pane_id)
                .is_none(),
            "a failed binding restore must leave the pane unbound"
        );
        assert_eq!(
            fixture
                .service
                .runtime_agent_surface_startup_phase_for_tests(&fixture.bound_pane_id),
            None,
            "a pane that fell back to the user-shell path must own no startup surface"
        );
        let replayed = fixture
            .service
            .event_log()
            .unwrap()
            .replay_for(&crate::protocol::event::EventAudience::AllPrimaries);
        assert!(
            replayed.iter().any(|event| event
                .payload
                .contains("snapshot resume agent session restore failed")),
            "a failed binding restore must report one diagnostic"
        );
        assert_eq!(
            replayed
                .iter()
                .filter(|event| event.payload.contains(r#""restarted":true"#))
                .count(),
            2,
            "every restored pane must still be restarted with a fresh primary pid"
        );

        let bound_environment =
            restored_pane_root_environment(&mut fixture.service, &fixture.bound_pane_id);
        let unbound_environment =
            restored_pane_root_environment(&mut fixture.service, &fixture.unbound_pane_id);
        assert!(
            environment_forwards_key(&bound_environment, &probe.key),
            "a pane that fell back to the user-shell path keeps the daemon environment"
        );
        assert!(
            environment_forwards_key(&unbound_environment, &probe.key),
            "an unbound restored pane keeps the daemon environment"
        );
        assert!(
            fixture
                .service
                .session()
                .windows()
                .iter()
                .flat_map(|window| window.panes())
                .all(|pane| pane.live),
            "a degraded restore must still leave every restored pane live"
        );

        fixture.cleanup();
    }

    /// Metadata fixtures retain their native owner before actual spawn. The
    /// existing observation-only gate captures exact witnesses without taking
    /// children; no native completion is claimed by factory or runtime Drop.
    async fn create_metadata_runtime(
        request: SessionFactoryRequest,
    ) -> (
        SessionRuntime,
        PaneProcessRetirementOwner,
        Vec<(u32, Option<u64>)>,
    ) {
        let native = PaneProcessRetirementOwner::default();
        let (spawned, witnesses) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let observer = async {
            let witnesses = witnesses.await?;
            release
                .send(false)
                .expect("factory must await probe release");
            Ok::<_, tokio::sync::oneshot::error::RecvError>(witnesses)
        };
        let (runtime, witnesses) = tokio::join!(
            SessionFactory::create_with_native_owner(
                request,
                native.clone(),
                Some(NativePaneStartupProbe {
                    spawned,
                    release: released
                })
            ),
            observer
        );
        (runtime.unwrap(), native, witnesses.unwrap())
    }

    /// Explicit fixture retirement occurs AFTER original metadata/artifact
    /// assertions. It uses the production bounded drain and strict original-PID
    /// ESRCH; it cannot substitute for the worker/session lifecycle regressions.
    async fn retire_metadata_fixture(
        native: PaneProcessRetirementOwner,
        witnesses: Vec<(u32, Option<u64>)>,
    ) {
        native.seal();
        drain_native_pane_retirement(
            &native,
            tokio::time::Instant::now() + NATIVE_PANE_RETIREMENT_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(native.outstanding(), 0);
        for (pid, start) in witnesses {
            let exact = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
            assert_eq!(
                rustix::process::test_kill_process(exact),
                Err(rustix::io::Errno::SRCH),
                "fixture retirement did not reap exact original child {pid} {start:?}"
            );
        }
    }

    async fn create_test_runtime(name: &str) -> SessionRuntime {
        let root = test_root(name);
        let control = root.join("control.sock");
        SessionFactory::create(test_request(name, root, control))
            .await
            .unwrap()
    }

    fn test_request(name: &str, root: PathBuf, control_path: PathBuf) -> SessionFactoryRequest {
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let mut session = Session::new_default(
            ResolvedShell::new(PathBuf::from("/bin/sh"), ShellSource::FallbackBinSh),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();
        session.id = SessionId::new('$', id);
        session.name = name.to_string();
        SessionFactoryRequest {
            session,
            owner_uid: crate::runtime::current_effective_uid(),
            created_at_unix_seconds: 100,
            config: SessionRuntimeConfig {
                layers: vec![ConfigLayer {
                    name: "session-factory-test".to_string(),
                    path: None,
                    format: ConfigFormat::Toml,
                    scope: ConfigScope::Primary,
                    trusted: true,
                    text: "[agents]\nshell_mode = \"pane\"\n[permissions]\nsandbox = \"policy-only\"\n"
                        .to_string(),
                }],
                root,
            },
            sockets: SessionSocketPublication {
                control_path,
                publish_control: false,
                message_path: None,
                event_path: None,
                publish_registry: false,
            },
            limits: SessionRuntimeLimits::default(),
            startup: SessionRuntimeStartup::Initial {
                explicit_command: Some("cat >/dev/null".to_string()),
                start_directory: None,
                environment: None,
            },
        }
    }

    fn test_root(name: &str) -> PathBuf {
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "mez-session-factory-{}-{name}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        root
    }
}
