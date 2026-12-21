//! Durable classic observations, with one bounded record per qualified daemon.
//! The caller must hold the daemon's current route lock. A stored session is
//! historical evidence only, not a registration, observer grant, or ACK.

use super::{HookEvent, MAX_SAFE_INTEGER};
use crate::error::{MezError, Result};
use crate::integrations::harness_pairing;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

const VERSION: u8 = 1;
const MAX_SESSIONS: usize = 256;
const MAX_RECEIPTS: usize = 64;
const MAX_BYTES: usize = 128 * 1024;

pub(super) fn path(root: &Path, uid: u32, pid: u32, birth: u64, boot: &str) -> PathBuf {
    harness_pairing::state_directory(root).join(format!("{uid}-{pid}-{birth}-copilot-{boot}.json"))
}

/// The same observational identity survives a receiving-server handoff.
/// It does not identify a requesting client and is never admission evidence.
pub(super) fn source_id(
    boot: &str,
    uid: u32,
    pid: u32,
    birth: u64,
    association: &str,
    session: &str,
) -> String {
    harness_pairing::digest(&[
        "copilot-managed-source/1",
        boot,
        &uid.to_string(),
        &pid.to_string(),
        &birth.to_string(),
        association,
        session,
    ])
}

/// Read the shared run fence under the same route lock as classic publication.
pub(super) fn read_session(
    path: &Path,
    association: &str,
    pairing_generation: u64,
    session: &str,
) -> Result<Option<Session>> {
    let Some(state) = harness_pairing::read_source_state::<Lifecycle>(path, MAX_BYTES)? else {
        return Ok(None);
    };
    state.validate()?;
    if state.association != association || state.pairing_generation > pairing_generation {
        return Err(MezError::conflict(
            "Copilot lifecycle route or association changed",
        ));
    }
    Ok(state.sessions.get(session).copied())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Phase {
    Ready,
    Running,
    ApprovalWait,
    InputWait,
    Interrupted,
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Session {
    pub(super) phase: Phase,
    pub(super) timestamp: u64,
    /// Only a newer classic SessionStart can establish another run.
    pub(super) run: u64,
    /// Retained across a reopen, including an End observed before any Start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) end_fence: Option<EndFence>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum EndFence {
    Unknown,
    Tick(u64),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lifecycle {
    version: u8,
    association: String,
    pairing_generation: u64,
    sessions: BTreeMap<String, Session>,
    receipts: VecDeque<HookEvent>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    gaps: VecDeque<HookEvent>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Disposition {
    Applied(Session),
    Gap,
}

impl Lifecycle {
    fn new(association: &str, pairing_generation: u64) -> Self {
        Self {
            version: VERSION,
            association: association.into(),
            pairing_generation,
            sessions: BTreeMap::new(),
            receipts: VecDeque::new(),
            gaps: VecDeque::new(),
        }
    }

    fn validate(&self) -> Result<()> {
        let mut ids = BTreeSet::new();
        if self.version != VERSION
            || !super::digest(&self.association)
            || !(1..=MAX_SAFE_INTEGER).contains(&self.pairing_generation)
            || self.sessions.len() > MAX_SESSIONS
            || self.receipts.len() > MAX_RECEIPTS
            || self.gaps.len() > MAX_RECEIPTS
            || self.sessions.iter().any(|(id, session)| {
                !super::session_id(id)
                    || !(1..=MAX_SAFE_INTEGER).contains(&session.timestamp)
                    || session.run > MAX_SAFE_INTEGER
                    || (session.run == 0 && session.phase != Phase::Ended)
            })
            || self.receipts.iter().any(|event| {
                !event.valid()
                    || !ids.insert(&event.event_id)
                    || self
                        .sessions
                        .get(&event.external_session_id)
                        .is_none_or(|session| session.timestamp < event.timestamp)
            })
            || self
                .gaps
                .iter()
                .any(|event| !event.valid() || !ids.insert(&event.event_id))
        {
            return Err(MezError::invalid_state("Copilot durable lifecycle invalid"));
        }
        Ok(())
    }

    fn record_gap(&mut self, event: HookEvent) -> Disposition {
        if self.gaps.len() == MAX_RECEIPTS {
            self.gaps.pop_front();
        }
        self.gaps.push_back(event);
        Disposition::Gap
    }

    fn settle(
        &mut self,
        event: HookEvent,
        end_tick: impl FnOnce() -> Option<u64>,
    ) -> Result<Disposition> {
        if !event.valid() {
            return Err(super::invalid());
        }
        let prior = self.sessions.get(&event.external_session_id).copied();
        if let Some(replayed) = self
            .receipts
            .iter()
            .find(|seen| seen.event_id == event.event_id)
        {
            return if replayed == &event {
                prior.map(Disposition::Applied).ok_or_else(|| {
                    MezError::invalid_state("Copilot lifecycle receipt has no session")
                })
            } else {
                Err(MezError::conflict(
                    "Copilot lifecycle event identity changed",
                ))
            };
        }
        if let Some(replayed) = self
            .gaps
            .iter()
            .find(|seen| seen.event_id == event.event_id)
        {
            return if replayed == &event {
                Ok(Disposition::Gap)
            } else {
                Err(MezError::conflict(
                    "Copilot lifecycle event identity changed",
                ))
            };
        }
        if prior.is_some_and(|session| event.timestamp <= session.timestamp)
            || prior.is_none() && self.sessions.len() >= MAX_SESSIONS
        {
            return Ok(self.record_gap(event));
        }
        let run = prior.map_or(0, |session| session.run);
        let (phase, run) = match event.event.as_str() {
            "sessionStart"
                if run < MAX_SAFE_INTEGER
                    && prior.is_none_or(|session| session.phase == Phase::Ended) =>
            {
                (Phase::Ready, run + 1)
            }
            "sessionStart" => return Ok(self.record_gap(event)),
            "sessionEnd" => (Phase::Ended, run),
            _ if prior.is_none_or(|session| session.phase == Phase::Ended) => {
                return Ok(self.record_gap(event));
            }
            "agentStop" => (Phase::Ready, run),
            "permission_prompt" => (Phase::ApprovalWait, run),
            "elicitation_dialog" => (Phase::InputWait, run),
            "errorOccurred" => (Phase::Interrupted, run),
            _ => (Phase::Running, run),
        };
        let session = Session {
            phase,
            timestamp: event.timestamp,
            run,
            end_fence: if phase == Phase::Ended {
                Some(end_tick().map_or(EndFence::Unknown, EndFence::Tick))
            } else {
                prior.and_then(|session| {
                    session
                        .end_fence
                        .or_else(|| (session.phase == Phase::Ended).then_some(EndFence::Unknown))
                })
            },
        };
        self.sessions
            .insert(event.external_session_id.clone(), session);
        if self.receipts.len() == MAX_RECEIPTS {
            self.receipts.pop_front();
        }
        self.receipts.push_back(event);
        Ok(Disposition::Applied(session))
    }
}

/// Load, reconcile, and atomically publish the bounded record. Re-publish
/// even exact retries: a visible rename alone does not prove a prior sync.
/// A gap records an unapplicable event without advancing the session fence.
pub(super) fn publish(
    path: &Path,
    association: &str,
    pairing_generation: u64,
    event: HookEvent,
    end_tick: impl FnOnce() -> Option<u64>,
    before_write: impl FnOnce() -> Result<()>,
) -> Result<Disposition> {
    let mut state = harness_pairing::read_source_state::<Lifecycle>(path, MAX_BYTES)?
        .unwrap_or_else(|| Lifecycle::new(association, pairing_generation));
    state.validate()?;
    if state.association != association
        || !(state.pairing_generation..=MAX_SAFE_INTEGER).contains(&pairing_generation)
    {
        return Err(MezError::conflict(
            "Copilot lifecycle route or association changed",
        ));
    }
    state.pairing_generation = pairing_generation;
    let session = state.settle(event, end_tick)?;
    before_write()?;
    harness_pairing::write_source_state(path, &state)?;
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASSOCIATION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn settle(path: &Path, event: HookEvent) -> Result<Disposition> {
        publish(path, ASSOCIATION, 1, event, || Some(123), || Ok(()))
    }

    fn applied(disposition: Disposition) -> Session {
        match disposition {
            Disposition::Applied(session) => session,
            Disposition::Gap => panic!("expected an applied lifecycle event"),
        }
    }

    fn event(id: u64, session: &str, kind: &str, timestamp: u64) -> HookEvent {
        HookEvent {
            event_id: format!("{id:032x}"),
            external_session_id: session.into(),
            event: kind.into(),
            timestamp,
            session_boundary: (kind == "sessionStart").then(|| "startup".into()),
        }
    }

    #[test]
    fn copilot_lifecycle_reopen_and_exact_retry_cannot_reactivate_ended_source() {
        struct Directory(std::path::PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        use std::os::unix::fs::DirBuilderExt;
        let dir =
            std::env::temp_dir().join(format!("mez-copilot-life-{:032x}", rand::random::<u128>()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let dir = Directory(dir);
        let path = dir.0.join("lifecycle.json");
        assert_eq!(
            applied(settle(&path, event(1, "first", "sessionStart", 5)).unwrap()).run,
            1
        );
        assert_eq!(
            applied(settle(&path, event(2, "second", "sessionStart", 5)).unwrap()).run,
            1
        );
        let ended = applied(settle(&path, event(3, "first", "sessionEnd", 6)).unwrap());
        assert_eq!(ended.phase, Phase::Ended);
        assert_eq!(ended.end_fence, Some(EndFence::Tick(123)));
        assert_eq!(
            settle(&path, event(1, "first", "sessionStart", 5)).unwrap(),
            Disposition::Applied(ended)
        );
        let before = std::fs::read(&path).unwrap();
        assert!(settle(&path, event(1, "first", "sessionStart", 7)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            settle(&path, event(4, "first", "preToolUse", 9)).unwrap(),
            Disposition::Gap
        );
        let reopened = applied(settle(&path, event(5, "first", "sessionStart", 8)).unwrap());
        assert_eq!(reopened.run, 2);
        assert_eq!(reopened.end_fence, Some(EndFence::Tick(123)));
        let opened = std::fs::read(&path).unwrap();
        // The replay still reports the recorded gap now that a run exists.
        assert_eq!(
            settle(&path, event(4, "first", "preToolUse", 9)).unwrap(),
            Disposition::Gap
        );
        assert!(settle(&path, event(4, "first", "preToolUse", 10)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), opened);
        assert_eq!(
            settle(&path, event(6, "first", "sessionEnd", 6)).unwrap(),
            Disposition::Gap
        );
        assert_eq!(
            applied(settle(&path, event(7, "second", "agentStop", 7)).unwrap()).phase,
            Phase::Ready
        );
        // A handoff may acknowledge an exact retained event, but a delayed
        // publisher from the previous generation must not change the record.
        publish(
            &path,
            ASSOCIATION,
            2,
            event(5, "first", "sessionStart", 8),
            || panic!("replay must not sample a new end boundary"),
            || Ok(()),
        )
        .unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(settle(&path, event(8, "first", "sessionEnd", 9)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // Put a directory at the destination. A failed storage operation
        // cannot return a settled session or overwrite the obstruction.
        let blocked = dir.0.join("blocked.json");
        std::fs::create_dir(&blocked).unwrap();
        assert!(settle(&blocked, event(9, "first", "sessionStart", 10)).is_err());
        assert!(blocked.is_dir());
        std::fs::remove_dir(&blocked).unwrap();
        assert_eq!(
            applied(settle(&blocked, event(9, "first", "sessionStart", 10)).unwrap()).run,
            1
        );

        let dangling = dir.0.join("dangling.json");
        let missing = dir.0.join("missing.json");
        std::os::unix::fs::symlink(&missing, &dangling).unwrap();
        assert!(settle(&dangling, event(10, "first", "sessionStart", 11)).is_err());
        assert_eq!(std::fs::read_link(&dangling).unwrap(), missing);
    }

    #[test]
    fn copilot_lifecycle_bounds_keep_existing_session_retirement_available() {
        let mut state = Lifecycle::new(ASSOCIATION, 1);
        for n in 1..=MAX_SESSIONS as u64 {
            state
                .settle(event(n, &format!("s{n}"), "sessionStart", 1), || None)
                .unwrap();
        }
        assert_eq!(state.receipts.len(), MAX_RECEIPTS);
        assert_eq!(
            state
                .settle(event(1, "s1", "sessionStart", 1), || None)
                .unwrap(),
            Disposition::Gap
        );
        for n in 300..400 {
            assert_eq!(
                state
                    .settle(event(n, "overflow", "sessionStart", 2), || None)
                    .unwrap(),
                Disposition::Gap
            );
        }
        assert_eq!(state.gaps.len(), MAX_RECEIPTS);
        assert_eq!(state.receipts.len(), MAX_RECEIPTS);
        assert_eq!(
            applied(
                state
                    .settle(event(401, "s1", "sessionEnd", 2), || Some(123))
                    .unwrap()
            )
            .phase,
            Phase::Ended
        );
        state.validate().unwrap();
        state.version += 1;
        assert!(state.validate().is_err());
    }
}
