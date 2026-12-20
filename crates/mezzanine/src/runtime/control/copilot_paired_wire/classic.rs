//! Bounded verification and durable classic lifecycle settlement. This lane
//! establishes historical lifecycle only, not a live observer or pane grant.

use super::{Event, Method, decode, lifecycle};
use crate::control::{ControlConnectionState, JsonRpcRequest};
use crate::error::{MezError, Result};
use crate::integrations::copilot_paired_hook::{
    GAP_PROTOCOL, HookEvent, HookReceipt, RECEIPT_PROTOCOL,
};
use crate::integrations::copilot_topology::classic_writer::ClassicWriter;
use crate::integrations::harness_pairing;
use crate::runtime::control::external_enrollment::PairedObservationSlot;
use crate::runtime::control::server_paired::peer_uid;
use crate::runtime::{RuntimeSessionService, UnixOriginProcess, current_effective_uid};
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
    claimed_server: String,
    generation: u64,
    event: HookEvent,
    deadline: Instant,
}

/// Produced only by the native writer and successful durable publication path.
/// Its route lock prevents a successor from publishing before actor adoption.
pub(crate) struct ClassicCommit {
    writer: ClassicWriter,
    work_origin: Arc<UnixOriginProcess>,
    root: PathBuf,
    socket: PathBuf,
    session: String,
    created: u64,
    receipt: serde_json::Value,
}

impl ClassicObservationWork {
    pub(crate) fn execute(self) -> Result<ClassicCommit> {
        if Instant::now() >= self.deadline {
            return Err(expired());
        }
        let pid = std::process::id();
        let start = harness_pairing::current_process_start_token(pid);
        let server = harness_pairing::server_instance_id(pid, start, &self.session, self.created);
        if start == 0 || server != self.claimed_server {
            return Err(MezError::conflict("Copilot receiving server changed"));
        }
        let writer = ClassicWriter::capture(
            &self.origin,
            &self.root,
            &server,
            &self.socket,
            self.generation,
        )?;
        let boot = crate::host::native_clock::native_boot_uuid()
            .ok_or_else(|| MezError::invalid_state("Copilot boot identity unavailable"))?;
        let daemon = writer.daemon();
        // Reuse the already published private state directory. The namespace
        // includes boot identity so a reboot cannot inherit an older session.
        // Keep the UID/PID/birth prefix for dead-incarnation grooming.
        let path = harness_pairing::state_directory(&self.root).join(format!(
            "{}-{}-{}-copilot-{boot}.json",
            self.origin.uid(),
            daemon.process_id,
            daemon.start_token,
        ));
        let event_id = self.event.event_id.clone();
        let external_session_id = self.event.external_session_id.clone();
        let disposition = lifecycle::publish(
            &path,
            writer.association(),
            self.generation,
            self.event,
            || {
                writer.revalidate(&self.origin)?;
                if Instant::now() >= self.deadline {
                    return Err(expired());
                }
                Ok(())
            },
        )
        .map_err(|error| {
            MezError::new(
                error.kind(),
                "Copilot durable lifecycle settlement unavailable",
            )
        })?;
        writer.revalidate(&self.origin)?;
        if Instant::now() >= self.deadline {
            return Err(expired());
        }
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
            pairing_generation: self.generation,
            server_instance: &server,
        })
        .map_err(|_| MezError::invalid_state("Copilot receipt encoding unavailable"))?;
        Ok(ClassicCommit {
            writer,
            work_origin: self.origin,
            root: self.root,
            socket: self.socket,
            session: self.session,
            created: self.created,
            receipt,
        })
    }
}

fn expired() -> MezError {
    MezError::conflict("Copilot classic observation expired")
}

impl RuntimeSessionService {
    pub(crate) fn prepare_copilot_classic_observation(
        &mut self,
        request: &JsonRpcRequest,
        connection: &ControlConnectionState,
    ) -> Result<(ClassicObservation, ClassicObservationWork)> {
        self.require_live()?;
        if request.method != crate::integrations::copilot_paired_hook::METHOD
            || connection.initialized()
            || request.id.len() > 256
        {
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
        let callback = decode(Method::Hook, request.params.as_deref())?;
        let Event::Hook {
            server_instance,
            event,
        } = callback.event
        else {
            return Err(super::invalid());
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
                claimed_server: server_instance,
                generation: callback.pairing_generation,
                event,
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
            Ok(format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{}}}"#,
                observation.request_id, committed.receipt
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
