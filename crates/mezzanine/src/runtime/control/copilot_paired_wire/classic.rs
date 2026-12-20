//! Bounded off-actor verification for the classic relinker. No storage or
//! enrollment is performed until the durable classic lifecycle owner is wired.

use super::{Event, Method, decode};
use crate::control::{ControlConnectionState, JsonRpcRequest};
use crate::error::{MezError, MezErrorKind, Result};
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
    deadline: Instant,
}

impl ClassicObservationWork {
    pub(crate) fn execute(self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(expired());
        }
        let pid = std::process::id();
        let start = harness_pairing::current_process_start_token(pid);
        let server = harness_pairing::server_instance_id(pid, start, &self.session, self.created);
        if start == 0 || server != self.claimed_server {
            return Err(MezError::conflict("Copilot receiving server changed"));
        }
        let _writer = ClassicWriter::capture(
            &self.origin,
            &self.root,
            &server,
            &self.socket,
            self.generation,
        )?;
        if Instant::now() >= self.deadline {
            return Err(expired());
        }
        Ok(())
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
            server_instance, ..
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
                deadline,
            },
        ))
    }

    /// Releases the reservation after physical worker return, even on failure or reply loss.
    pub(crate) fn complete_copilot_classic_observation(
        &mut self,
        observation: ClassicObservation,
        worker: Result<()>,
    ) -> String {
        let error = self
            .control
            .external_agents_mut()
            .enrollments
            .settle_paired_observation(observation.slot)
            .and(worker)
            .and_then(|()| self.require_live())
            .err()
            .unwrap_or_else(|| {
                if Instant::now() >= observation.deadline {
                    expired()
                } else {
                    MezError::new(
                        MezErrorKind::NotImplemented,
                        "Copilot classic durable settlement unavailable",
                    )
                }
            });
        crate::runtime::runtime_json_rpc_error(
            &observation.request_id,
            error.kind(),
            error.message(),
        )
    }
}
