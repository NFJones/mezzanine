//! Bounded verification and durable classic lifecycle settlement. This lane
//! establishes historical lifecycle only, not a live observer or pane grant.

use super::{Callback, Event, Method, decode, lifecycle, managed, status};
use crate::control::{ControlConnectionState, JsonRpcRequest};
use crate::error::{MezError, Result};
use crate::integrations::copilot_paired_hook::{
    GAP_PROTOCOL, HookEvent, HookReceipt, RECEIPT_PROTOCOL,
};
use crate::integrations::copilot_topology::classic_writer::ClassicWriter;
use crate::integrations::copilot_topology::extension_writer::ExtensionWriter;
use crate::integrations::harness_pairing;
use crate::runtime::control::external_enrollment::PairedObservationSlot;
use crate::runtime::control::server_paired::peer_uid;
use crate::runtime::{RuntimeSessionService, UnixOriginProcess, current_effective_uid};
use crate::storage::token_usage::TokenUsageStore;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Actor-owned reservation and original reply selector. Never cloned into a worker.
pub(crate) struct ClassicObservation {
    slot: PairedObservationSlot,
    request_id: String,
    deadline: Instant,
}

/// Worker inputs are frozen from the original connection and receiving service.
pub(crate) struct ClassicObservationWork {
    origin: Arc<UnixOriginProcess>,
    root: PathBuf,
    socket: PathBuf,
    session: String,
    created: u64,
    callback: Callback,
    store: Option<TokenUsageStore>,
    deadline: Instant,
}

/// Produced only by the native writer and successful durable publication path.
/// Its route lock prevents a successor from publishing before actor adoption.
pub(crate) struct ClassicCommit {
    writer: QualifiedWriter,
    work_origin: Arc<UnixOriginProcess>,
    root: PathBuf,
    socket: PathBuf,
    session: String,
    created: u64,
    settlement: managed::Settlement,
}

enum QualifiedWriter {
    Classic(ClassicWriter),
    Extension(ExtensionWriter),
}

impl QualifiedWriter {
    fn daemon_is_live(&self) -> bool {
        match self {
            Self::Classic(writer) => writer.daemon_is_live(),
            Self::Extension(writer) => writer.daemon_is_live(),
        }
    }
}

impl ClassicObservationWork {
    pub(crate) fn execute(self) -> Result<ClassicCommit> {
        if Instant::now() >= self.deadline {
            return Err(expired());
        }
        let pid = std::process::id();
        let start = harness_pairing::current_process_start_token(pid);
        let server = harness_pairing::server_instance_id(pid, start, &self.session, self.created);
        if start == 0 {
            return Err(MezError::conflict("Copilot receiving server changed"));
        }
        let generation = self.callback.pairing_generation;
        let deadline = self.deadline;
        let check_deadline = || {
            if Instant::now() >= deadline {
                Err(expired())
            } else {
                Ok(())
            }
        };
        let (writer, settlement) = match self.callback.event {
            Event::Hook {
                server_instance,
                event,
            } => {
                if server_instance != server {
                    return Err(MezError::conflict("Copilot receiving server changed"));
                }
                let writer = ClassicWriter::capture(
                    &self.origin,
                    &self.root,
                    &server,
                    &self.socket,
                    generation,
                )?;
                let (receipt, status) = settle_classic(
                    &self.origin,
                    &self.root,
                    &writer,
                    &server,
                    generation,
                    event,
                    check_deadline,
                )?;
                (
                    QualifiedWriter::Classic(writer),
                    managed::Settlement {
                        receipt,
                        status,
                        checkpoint: None,
                    },
                )
            }
            _ => {
                let writer = ExtensionWriter::capture(
                    &self.origin,
                    &self.root,
                    &server,
                    &self.socket,
                    generation,
                )?;
                let settlement = managed::settle(
                    &self.root,
                    &self.origin,
                    &writer,
                    self.store.as_ref(),
                    self.callback,
                    &server,
                    check_deadline,
                )?;
                (QualifiedWriter::Extension(writer), settlement)
            }
        };
        Ok(ClassicCommit {
            writer,
            work_origin: self.origin,
            root: self.root,
            socket: self.socket,
            session: self.session,
            created: self.created,
            settlement,
        })
    }
}

fn settle_classic(
    origin: &UnixOriginProcess,
    root: &std::path::Path,
    writer: &ClassicWriter,
    server: &str,
    generation: u64,
    event: HookEvent,
    check_deadline: impl Fn() -> Result<()>,
) -> Result<(serde_json::Value, Option<status::Update>)> {
    let boot = crate::host::native_clock::native_boot_uuid()
        .ok_or_else(|| MezError::invalid_state("Copilot boot identity unavailable"))?;
    let daemon = writer.daemon();
    // Reuse the already published private state directory. The namespace
    // includes boot identity so a reboot cannot inherit an older session.
    // Keep the UID/PID/birth prefix for dead-incarnation grooming.
    let path = lifecycle::path(
        root,
        origin.uid(),
        daemon.process_id,
        daemon.start_token,
        &boot,
    );
    let event_id = event.event_id.clone();
    let external_session_id = event.external_session_id.clone();
    let disposition = lifecycle::publish(
        &path,
        writer.association(),
        generation,
        event,
        || end_birth_tick(&boot),
        || {
            writer.revalidate(origin)?;
            check_deadline()
        },
    )
    .map_err(|error| {
        MezError::new(
            error.kind(),
            "Copilot durable lifecycle settlement unavailable",
        )
    })?;
    writer.revalidate(origin)?;
    check_deadline()?;
    let durable = matches!(disposition, lifecycle::Disposition::Applied(_));
    let receipt = serde_json::to_value(HookReceipt {
        protocol: if durable {
            RECEIPT_PROTOCOL
        } else {
            GAP_PROTOCOL
        },
        durable,
        event_id: &event_id,
        external_session_id: &external_session_id,
        pairing_generation: generation,
        server_instance: server,
    })
    .map_err(|_| MezError::invalid_state("Copilot receipt encoding unavailable"))?;
    let update = match disposition {
        lifecycle::Disposition::Applied(session) => Some(status::Update::Lifecycle {
            source: lifecycle::source_id(
                &boot,
                origin.uid(),
                daemon.process_id,
                daemon.start_token,
                writer.association(),
                &external_session_id,
            ),
            phase: session.phase,
            run: session.run,
            generation,
        }),
        lifecycle::Disposition::Gap => None,
    };
    Ok((receipt, update))
}

/// Match Linux procfs field 22 (boot-relative USER_HZ). Round the sampled
/// millisecond upward and require a strictly newer birth tick at admission.
fn end_birth_tick(boot: &str) -> Option<u64> {
    let clock = crate::host::native_clock::NativeBootClock::capture()?;
    if clock.boot_uuid() != boot {
        return None;
    }
    // SAFETY: _SC_CLK_TCK queries a fixed kernel ABI rate, without pointers.
    let ticks = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    if ticks == 0 {
        return None;
    }
    Some(clock.millis()?.checked_add(1)?.checked_mul(ticks)? / 1000)
}

fn expired() -> MezError {
    MezError::conflict("Copilot classic observation expired")
}

impl RuntimeSessionService {
    pub(crate) fn handles_copilot_paired_observation(method: &str) -> bool {
        Method::parse(method).is_some()
    }

    pub(crate) fn prepare_copilot_classic_observation(
        &mut self,
        request: &JsonRpcRequest,
        connection: &ControlConnectionState,
    ) -> Result<(ClassicObservation, ClassicObservationWork)> {
        self.require_live()?;
        let method = Method::parse(&request.method).ok_or_else(super::invalid)?;
        if connection.initialized() || request.id.len() > 256 {
            return Err(MezError::forbidden("Copilot classic ingress unavailable"));
        }
        let uid = peer_uid(connection)?;
        let origin = connection
            .unix_origin()
            .filter(|origin| {
                uid == current_effective_uid() && origin.uid() == uid && origin.writer_confirmed()
            })
            .ok_or_else(|| MezError::forbidden("Copilot classic writer unavailable"))?
            .clone();
        let callback = decode(method, request.params.as_deref())?;
        let store = if matches!(callback.event, Event::Terminal { .. }) {
            self.persistence.cloned_token_usage_store()
        } else {
            None
        };
        let root = self
            .integration
            .config_root()
            .ok_or_else(|| MezError::forbidden("Copilot receiving root unavailable"))?
            .to_path_buf();
        let deadline = Instant::now() + Duration::from_secs(2);
        let slot = self
            .control
            .external_agents_mut()
            .enrollments
            .reserve_paired_observation()?;
        Ok((
            ClassicObservation {
                slot,
                request_id: request.id.clone(),
                deadline,
            },
            ClassicObservationWork {
                origin,
                root,
                socket: self.session.socket_path().to_path_buf(),
                session: self.session.id.to_string(),
                created: self.session.created_at_unix_seconds(),
                callback,
                store,
                deadline,
            },
        ))
    }

    /// Releases the reservation after physical worker return, even on failure or reply loss.
    pub(crate) fn complete_copilot_classic_observation(
        &mut self,
        observation: ClassicObservation,
        worker: Result<ClassicCommit>,
        connection: &ControlConnectionState,
    ) -> String {
        let result = (|| {
            self.control
                .external_agents_mut()
                .enrollments
                .settle_paired_observation(observation.slot)?;
            let committed = worker?;
            self.require_live()?;
            if Instant::now() >= observation.deadline {
                return Err(expired());
            }
            // No filesystem reads on the actor. The exact captured root and
            // destination must still be in use, and the route lock remains held.
            if self.integration.config_root() != Some(committed.root.as_path())
                || self.session.socket_path() != committed.socket
                || self.session.id.to_string() != committed.session
                || self.session.created_at_unix_seconds() != committed.created
                || connection.initialized()
                || !connection.unix_origin().is_some_and(|origin| {
                    Arc::ptr_eq(origin, &committed.work_origin)
                        && origin.writer_confirmed()
                        && origin.is_live()
                })
                || !committed.writer.daemon_is_live()
            {
                return Err(MezError::conflict(
                    "Copilot classic settlement owner changed",
                ));
            }
            if let Some((model, checkpoint)) = committed.settlement.checkpoint {
                self.adopt_managed_copilot_checkpoint(model, checkpoint);
            }
            if let Some(status) = committed.settlement.status {
                self.control
                    .copilot_managed_status
                    .apply(status, crate::runtime::current_unix_seconds());
            }
            Ok(format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{}}}"#,
                observation.request_id, committed.settlement.receipt
            ))
        })();
        match result {
            Ok(body) => body,
            Err(error) => crate::runtime::runtime_json_rpc_error(
                &observation.request_id,
                error.kind(),
                error.message(),
            ),
        }
    }
}
