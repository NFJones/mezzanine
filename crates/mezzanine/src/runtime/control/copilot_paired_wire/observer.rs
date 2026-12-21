//! Durable observer fences for a single managed daemon. Callers hold the
//! daemon's selected-route lock and prove the socket writer independently.

use super::{GapReason, MAX_SAFE_INTEGER, Observer};
use crate::error::{MezError, Result};
use crate::integrations::harness_pairing;
use mez_mux::process::ProcessParentIdentity;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub(super) const LEASE_SECONDS: u64 = 60;
const MAX_SESSIONS: usize = 256;
const MAX_BYTES: usize = 256 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observers {
    association: String,
    sessions: BTreeMap<String, Binding>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub(super) route: u64,
    pub(super) run: u64,
    pub(super) epoch: u64,
    pub(super) witness: String,
    writer: (u32, u64),
    nonce: Option<String>,
    sequence: u64,
    pub(super) expires: u64,
    pub(super) gap: Option<GapReason>,
}

fn writer_key(writer: &ProcessParentIdentity) -> (u32, u64) {
    (writer.process_id, writer.start_token)
}

impl Observers {
    pub(super) fn load(path: &Path, association: &str) -> Result<Self> {
        let value =
            harness_pairing::read_source_state::<Self>(path, MAX_BYTES)?.unwrap_or_else(|| Self {
                association: association.into(),
                sessions: BTreeMap::new(),
            });
        if value.association != association || value.sessions.len() > MAX_SESSIONS {
            return Err(MezError::conflict("Copilot observer state unavailable"));
        }
        Ok(value)
    }

    pub(super) fn save(&self, path: &Path) -> Result<()> {
        harness_pairing::write_source_state(path, self)
    }

    pub(super) fn binding(&self, session: &str) -> Option<&Binding> {
        self.sessions.get(session)
    }

    pub(super) fn attach(
        &mut self,
        session: &str,
        route: u64,
        run: u64,
        writer: &ProcessParentIdentity,
        now: u64,
    ) -> Result<&Binding> {
        let prior = self.sessions.get(session);
        let key = writer_key(writer);
        if let Some(prior) = prior {
            if prior.run > run || prior.route > route {
                return Err(MezError::conflict("Copilot observer run changed"));
            }
            if prior.run == run && prior.route == route {
                if prior.writer == key && prior.expires > now {
                    return Ok(&self.sessions[session]);
                }
                if prior.writer != key
                    && !harness_pairing::incarnation_is_gone_with_identity(
                        prior.writer.0,
                        prior.writer.1,
                        mez_mux::process::process_parent_identity_for_pid(prior.writer.0),
                    )
                {
                    return Err(MezError::conflict("Copilot observer writer is still owned"));
                }
            }
        } else if self.sessions.len() >= MAX_SESSIONS {
            return Err(MezError::conflict("Copilot observer capacity unavailable"));
        }
        let epoch = prior
            .map_or(0, |binding| binding.epoch)
            .checked_add(1)
            .filter(|epoch| *epoch <= MAX_SAFE_INTEGER)
            .ok_or_else(|| MezError::invalid_state("Copilot observer epoch exhausted"))?;
        let entropy = format!(
            "{:032x}{:032x}",
            rand::random::<u128>(),
            rand::random::<u128>()
        );
        self.sessions.insert(
            session.into(),
            Binding {
                route,
                run,
                epoch,
                witness: entropy,
                writer: key,
                nonce: None,
                sequence: 0,
                expires: now.saturating_add(LEASE_SECONDS),
                gap: prior
                    .filter(|binding| binding.run == run)
                    .and_then(|binding| binding.gap),
            },
        );
        Ok(&self.sessions[session])
    }

    pub(super) fn select(
        &mut self,
        session: &str,
        route: u64,
        run: u64,
        writer: &ProcessParentIdentity,
        selector: &Observer,
        now: u64,
    ) -> Option<&mut Binding> {
        self.sessions.get_mut(session).filter(|binding| {
            binding.route == route
                && binding.run == run
                && binding.writer == writer_key(writer)
                && binding.expires > now
                && selector.generation == run
                && selector.epoch == binding.epoch
                && selector.witness == binding.witness
                && binding
                    .nonce
                    .as_ref()
                    .is_none_or(|nonce| nonce == &selector.id)
        })
    }
}

impl Binding {
    pub(super) fn pulse(&mut self, selector: &Observer, sequence: u64, now: u64) -> Result<bool> {
        if sequence == self.sequence && self.proven() {
            return Ok(false);
        }
        if self.sequence.checked_add(1) != Some(sequence) {
            return Err(MezError::conflict("Copilot observer pulse is out of order"));
        }
        self.nonce.get_or_insert_with(|| selector.id.clone());
        self.sequence = sequence;
        self.expires = now.saturating_add(LEASE_SECONDS);
        Ok(true)
    }

    pub(super) fn proven(&self) -> bool {
        self.nonce.is_some() && self.sequence > 0
    }
}
