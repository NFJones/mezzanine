//! Detached status is a projection of verified settlement, never admission.

use super::{GapReason, lifecycle::Phase};
use crate::runtime::UnixParentProcess;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const MAX_ROWS: usize = 128;

pub(super) enum Update {
    Observer(Box<Row>),
    Lifecycle {
        source: String,
        phase: Phase,
        run: u64,
        generation: u64,
    },
}

#[derive(Debug, Default)]
pub(in crate::runtime::control) struct ManagedStatus(BTreeMap<String, Row>);

#[derive(Debug)]
pub(super) struct Row {
    pub(super) source: String,
    pub(super) session: String,
    pub(super) phase: Phase,
    pub(super) run: u64,
    pub(super) epoch: u64,
    pub(super) generation: u64,
    pub(super) expires: u64,
    pub(super) original: Option<String>,
    pub(super) server: String,
    pub(super) route: RouteWatch,
    pub(super) daemon: Arc<UnixParentProcess>,
    pub(super) writer: Arc<crate::runtime::UnixOriginProcess>,
    pub(super) gap: Option<GapReason>,
}

/// Captured on the worker while holding the verified route lock. Pairing
/// publishes by replacement; any change to the watched inode invalidates
/// this projection. Never drain events: invalidation is permanent.
#[derive(Debug)]
pub(super) struct RouteWatch(std::os::fd::OwnedFd);

impl RouteWatch {
    #[cfg(target_os = "linux")]
    pub(super) fn capture(path: &std::path::Path) -> Option<Self> {
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok()?;
        inotify::add_watch(
            &fd,
            path,
            WatchFlags::ATTRIB
                | WatchFlags::MODIFY
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF,
        )
        .ok()?;
        Some(Self(fd))
    }

    fn current(&self) -> bool {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let mut fds = [PollFd::new(&self.0, PollFlags::IN)];
        matches!(
            poll(
                &mut fds,
                Some(&Timespec {
                    tv_sec: 0,
                    tv_nsec: 0
                })
            ),
            Ok(0)
        )
    }
}

impl Row {
    fn current(&self, now: u64) -> bool {
        self.expires > now && self.daemon.is_live() && self.writer.is_live() && self.route.current()
    }
}

impl ManagedStatus {
    pub(super) fn apply(&mut self, update: Update, now: u64) {
        match update {
            Update::Observer(row) => self.publish(*row, now),
            Update::Lifecycle {
                source,
                phase,
                run,
                generation,
            } => {
                self.lifecycle(&source, phase, run, generation);
            }
        }
    }

    pub(super) fn publish(&mut self, row: Row, now: u64) {
        self.prune(now);
        if self.0.contains_key(&row.source) || self.0.len() < MAX_ROWS {
            self.0.insert(row.source.clone(), row);
        }
    }

    pub(super) fn lifecycle(&mut self, id: &str, phase: Phase, run: u64, generation: u64) {
        if let Some(row) = self.0.get_mut(id) {
            if phase == Phase::Ended || row.run != run || row.generation != generation {
                self.0.remove(id);
            } else {
                row.phase = phase;
            }
        }
    }

    pub(in crate::runtime::control) fn prune(&mut self, now: u64) -> usize {
        let before = self.0.len();
        self.0.retain(|_, row| row.current(now));
        before - self.0.len()
    }

    pub(in crate::runtime::control) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(in crate::runtime::control) fn rows(&self, now: u64) -> impl Iterator<Item = Value> + '_ {
        self.0.values().filter(move |row| row.current(now)).map(|row| {
            let rehomed = row.original.as_ref().map_or(row.generation > 1, |original| original != &row.server);
            json!({
                "agent_id":row.source, "paired_source_id":row.source,
                "pane_id":null, "window_id":null, "kind":"primary", "harness":"copilot",
                "harness_version":"best-effort", "display_name":"Copilot", "objective":null,
                "generation":row.run, "external_session_id":row.session, "status":row.phase,
                "status_source":"external-reported", "telemetry_health":"paired",
                "usage_coverage":"unavailable-source-continuity", "usage_gap":row.gap,
                "presence_source":"server-paired-telemetry-lease", "controls":[], "native":false,
                "source_scope":"server", "paired_original_server":row.original,
                "paired_current_server":row.server, "pairing_generation":row.generation,
                "observer_epoch":row.epoch, "no_original":row.original.is_none(), "rehomed":rehomed,
                "pairing_state":if rehomed {"rehomed"} else if row.original.is_none() {"no-original"} else {"paired-original"},
            })
        })
    }
}
