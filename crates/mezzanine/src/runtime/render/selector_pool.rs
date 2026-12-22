//! Bounded worker pool for agent-prompt selector refreshes.
//!
//! Selector refreshes used to spawn one detached OS thread per (client, pane)
//! generation. A burst of invalidations therefore left several full skill
//! catalog walks, issue-database opens, and transcript enumerations running at
//! once, and nothing ever joined or cancelled them. This module owns a
//! per-session pool of bounded workers instead: requests carry their generation,
//! superseded generations are skipped before the expensive walk, a saturated
//! pool reports back so the caller keeps its prior candidates, and teardown
//! stops and joins every worker.

use super::SelectorExtraCandidate;
use mez_core::ids::ClientId;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Number of selector-refresh workers owned by one session.
pub(crate) const RUNTIME_AGENT_SELECTOR_REFRESH_WORKERS: usize = 2;

/// Selector refresh key: exact client plus pane owner.
pub(crate) type RuntimeAgentSelectorRefreshKey = (ClientId, String);

/// Owned inputs one worker consumes without touching serialized actor state.
pub(crate) struct RuntimeAgentSelectorRefreshSnapshot {
    /// In-memory candidates already known to the actor.
    pub(crate) candidates: Vec<SelectorExtraCandidate>,
    /// Configured user root whose skill and macro catalogs are discovered.
    pub(crate) user_config_root: Option<std::path::PathBuf>,
    /// Trusted project root whose project catalogs may apply.
    pub(crate) project_root: Option<std::path::PathBuf>,
    /// Issue database the refresh may read, when issue commands are enabled.
    pub(crate) issue_database_path: Option<crate::storage::issues::IssueDatabasePath>,
    /// Transcript store the refresh may enumerate, when one is configured.
    pub(crate) transcript_store: Option<crate::storage::transcript::AgentTranscriptStore>,
    /// Session-title policy applied when the refresh reads saved sessions.
    pub(crate) session_title_policy: crate::session_title::SessionTitlePolicy,
    /// Test-only gate that holds a worker before it starts the expensive walk.
    #[cfg(test)]
    pub(crate) test_gate: Option<Receiver<()>>,
    /// Test-only receipt for this exact request after stop/supersession checks.
    #[cfg(test)]
    pub(crate) test_claimed: Option<SyncSender<()>>,
}

/// One queued selector refresh.
pub(crate) struct RuntimeAgentSelectorRefreshRequest {
    /// Exact client and pane owner the request belongs to.
    key: RuntimeAgentSelectorRefreshKey,
    /// Generation stamped by the actor when the request was submitted.
    generation: u64,
    /// Immutable snapshot the worker walks.
    snapshot: RuntimeAgentSelectorRefreshSnapshot,
    /// Result channel the actor polls.
    sender: SyncSender<Vec<SelectorExtraCandidate>>,
}

/// Fixture-only observation of a normally submitted request.
#[cfg(test)]
struct SelectorRefreshObservation {
    excluded_panes: Vec<String>,
    key: Option<RuntimeAgentSelectorRefreshKey>,
    claimed: SyncSender<(RuntimeAgentSelectorRefreshKey, Option<std::path::PathBuf>)>,
    release: Receiver<()>,
    completed: SyncSender<()>,
}

/// Outcome of submitting one refresh request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeAgentSelectorRefreshOutcome {
    /// The request is queued or already running.
    Queued,
    /// Every worker and the queue are busy; the caller keeps prior candidates.
    Saturated,
    /// The pool is stopped; the caller must settle the refresh itself.
    Stopped,
}

/// Bounded pool of selector-refresh workers owned by one session.
pub(crate) struct RuntimeAgentSelectorRefreshPool {
    /// Queue into the workers; `None` once the pool is stopped.
    sender: Option<SyncSender<RuntimeAgentSelectorRefreshRequest>>,
    /// Latest submitted generation per key, used to skip superseded work.
    latest: Arc<Mutex<HashMap<RuntimeAgentSelectorRefreshKey, u64>>>,
    /// Stop flag checked by every worker before and after dequeueing.
    stop: Arc<AtomicBool>,
    /// Workers started since the pool was created.
    started_workers: Arc<AtomicUsize>,
    /// Workers currently inside the worker loop.
    live_workers: Arc<AtomicUsize>,
    /// Advances when a worker removes a request and frees a queue slot.
    dequeue_generation: Arc<AtomicUsize>,
    /// Worker handles joined on shutdown.
    handles: Vec<JoinHandle<()>>,
    /// Nonblocking test observation after stop is set and before joins begin.
    #[cfg(test)]
    shutdown_started: Option<SyncSender<()>>,
    #[cfg(test)]
    next_observation: Arc<Mutex<Option<SelectorRefreshObservation>>>,
}

impl RuntimeAgentSelectorRefreshPool {
    /// Starts one pool with its bounded channel and configured workers.
    pub(crate) fn new() -> Self {
        Self::with_workers(RUNTIME_AGENT_SELECTOR_REFRESH_WORKERS)
    }

    /// Starts one pool with an explicit worker count.
    fn with_workers(workers: usize) -> Self {
        let (sender, receiver) = std::sync::mpsc::sync_channel(workers.max(1));
        let receiver = Arc::new(Mutex::new(receiver));
        let latest = Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let started_workers = Arc::new(AtomicUsize::new(0));
        let live_workers = Arc::new(AtomicUsize::new(0));
        let dequeue_generation = Arc::new(AtomicUsize::new(0));
        #[cfg(test)]
        let next_observation = Arc::new(Mutex::new(None));
        let mut handles = Vec::new();
        for index in 0..workers.max(1) {
            let receiver = Arc::clone(&receiver);
            let latest = Arc::clone(&latest);
            let stop = Arc::clone(&stop);
            let started_workers = Arc::clone(&started_workers);
            let live_workers = Arc::clone(&live_workers);
            let dequeue_generation = Arc::clone(&dequeue_generation);
            #[cfg(test)]
            let next_observation = Arc::clone(&next_observation);
            let spawned = std::thread::Builder::new()
                .name(format!("mez-selector-refresh-{index}"))
                .spawn(move || {
                    started_workers.fetch_add(1, Ordering::SeqCst);
                    live_workers.fetch_add(1, Ordering::SeqCst);
                    run_selector_refresh_worker(
                        &receiver,
                        &latest,
                        &stop,
                        &dequeue_generation,
                        #[cfg(test)]
                        &next_observation,
                    );
                    live_workers.fetch_sub(1, Ordering::SeqCst);
                });
            if let Ok(handle) = spawned {
                handles.push(handle);
            }
        }
        Self {
            sender: Some(sender),
            latest,
            stop,
            started_workers,
            live_workers,
            dequeue_generation,
            handles,
            #[cfg(test)]
            shutdown_started: None,
            #[cfg(test)]
            next_observation,
        }
    }

    /// Samples queue progress without waiting for a worker or acquiring a lock.
    pub(super) fn dequeue_generation(&self) -> usize {
        self.dequeue_generation.load(Ordering::SeqCst)
    }

    /// Records the newest generation for one key without queueing work.
    ///
    /// A saturated pool still has to know the newest generation: work already
    /// queued for an older generation must be skipped rather than walked.
    pub(crate) fn record_generation(&self, key: &RuntimeAgentSelectorRefreshKey, generation: u64) {
        if let Ok(mut latest) = self.latest.lock() {
            latest.insert(key.clone(), generation);
        }
    }

    /// Submits one refresh request to the pool.
    pub(crate) fn submit(
        &self,
        key: RuntimeAgentSelectorRefreshKey,
        generation: u64,
        snapshot: RuntimeAgentSelectorRefreshSnapshot,
        sender: SyncSender<Vec<SelectorExtraCandidate>>,
    ) -> RuntimeAgentSelectorRefreshOutcome {
        self.record_generation(&key, generation);
        let Some(pool_sender) = self.sender.as_ref() else {
            return RuntimeAgentSelectorRefreshOutcome::Stopped;
        };
        // Keep the fixture lock through the nonblocking send so a worker
        // cannot claim before the first eligible queued key is bound.
        #[cfg(test)]
        let mut next = self.next_observation.lock().unwrap();
        #[cfg(test)]
        let binding = next
            .as_mut()
            .filter(|observer| observer.key.is_none() && !observer.excluded_panes.contains(&key.1))
            .map(|observer| (&mut observer.key, key.clone()));
        let request = RuntimeAgentSelectorRefreshRequest {
            key,
            generation,
            snapshot,
            sender,
        };
        match pool_sender.try_send(request) {
            Ok(()) => {
                #[cfg(test)]
                if let Some((bound_key, key)) = binding {
                    *bound_key = Some(key);
                }
                RuntimeAgentSelectorRefreshOutcome::Queued
            }
            Err(TrySendError::Full(_)) => RuntimeAgentSelectorRefreshOutcome::Saturated,
            Err(TrySendError::Disconnected(_)) => RuntimeAgentSelectorRefreshOutcome::Stopped,
        }
    }

    /// Stops every worker and waits for it to exit.
    ///
    /// A worker waiting on the queue exits as soon as the sender drops, but a
    /// worker already inside a walk observes the stop flag only when that walk
    /// returns. Shutdown therefore waits for at most one in-flight walk per
    /// worker, bounded by the store budgets the walk itself uses (the issues
    /// read alone shares the five second flock and busy budget), and callers
    /// that need a hard bound must add their own checkpoint inside the walk.
    pub(crate) fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        #[cfg(test)]
        if let Some(observer) = self.shutdown_started.take() {
            let _ = observer.try_send(());
        }
        self.sender = None;
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
        #[cfg(test)]
        self.next_observation.lock().unwrap().take();
    }

    /// Installs a test observation only; no caller can alter the stop decision.
    #[cfg(test)]
    pub(crate) fn observe_shutdown_for_tests(&mut self, observer: SyncSender<()>) {
        self.shutdown_started = Some(observer);
    }

    /// Holds the first claimed refresh for the next normally queued key.
    #[cfg(test)]
    pub(crate) fn observe_next_refresh_for_tests(
        &mut self,
        claimed: SyncSender<(RuntimeAgentSelectorRefreshKey, Option<std::path::PathBuf>)>,
        release: Receiver<()>,
        completed: SyncSender<()>,
    ) {
        self.observe_next_refresh_excluding_panes_for_tests(
            Vec::new(),
            claimed,
            release,
            completed,
        );
    }

    /// Holds the next refresh for a pane created after fixture setup.
    #[cfg(test)]
    pub(crate) fn observe_next_refresh_excluding_panes_for_tests(
        &mut self,
        excluded_panes: Vec<String>,
        claimed: SyncSender<(RuntimeAgentSelectorRefreshKey, Option<std::path::PathBuf>)>,
        release: Receiver<()>,
        completed: SyncSender<()>,
    ) {
        *self.next_observation.lock().unwrap() = Some(SelectorRefreshObservation {
            excluded_panes,
            key: None,
            claimed,
            release,
            completed,
        });
    }

    /// Returns how many workers this pool started.
    #[cfg(test)]
    pub(crate) fn started_workers(&self) -> usize {
        self.started_workers.load(Ordering::SeqCst)
    }

    /// Returns how many workers are currently inside the worker loop.
    #[cfg(test)]
    pub(crate) fn live_workers(&self) -> usize {
        self.live_workers.load(Ordering::SeqCst)
    }
}

/// Runs one worker until the pool stops or every sender disappears.
fn run_selector_refresh_worker(
    receiver: &Arc<Mutex<Receiver<RuntimeAgentSelectorRefreshRequest>>>,
    latest: &Arc<Mutex<HashMap<RuntimeAgentSelectorRefreshKey, u64>>>,
    stop: &Arc<AtomicBool>,
    dequeue_generation: &AtomicUsize,
    #[cfg(test)] next_observation: &Mutex<Option<SelectorRefreshObservation>>,
) {
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let request = match receiver.lock() {
            Ok(receiver) => match receiver.recv() {
                Ok(request) => request,
                Err(_) => return,
            },
            Err(_) => return,
        };
        dequeue_generation.fetch_add(1, Ordering::SeqCst);
        if stop.load(Ordering::SeqCst) {
            return;
        }
        if selector_refresh_is_superseded(latest, &request.key, request.generation) {
            continue;
        }
        // A skipped generation cannot consume the one-shot observation. Only
        // this key's first real walk can claim it, and no gate holds the lock.
        #[cfg(test)]
        let observation = {
            let mut next = next_observation.lock().unwrap();
            if next.as_ref().and_then(|value| value.key.as_ref()) == Some(&request.key) {
                next.take()
            } else {
                None
            }
        };
        #[cfg(test)]
        if let Some(claimed) = request.snapshot.test_claimed.as_ref() {
            let _ = claimed.try_send(());
        }
        #[cfg(test)]
        if let Some(gate) = request.snapshot.test_gate.as_ref() {
            let _ = gate.recv();
        }
        #[cfg(test)]
        if let Some(observation) = &observation {
            let root = request
                .snapshot
                .transcript_store
                .as_ref()
                .map(|store| store.root().to_owned());
            let _ = observation.claimed.try_send((request.key.clone(), root));
            let _ = observation.release.recv();
        }
        let candidates = super::input::runtime_agent_selector_extra_candidates_from_snapshot(
            request.snapshot.candidates,
            request.snapshot.user_config_root,
            request.snapshot.project_root,
            request.snapshot.issue_database_path,
            request.snapshot.transcript_store,
            request.snapshot.session_title_policy,
        );
        let _ = request.sender.send(candidates);
        #[cfg(test)]
        if let Some(observation) = observation {
            let _ = observation.completed.try_send(());
        }
    }
}

/// Reports whether a newer generation replaced one queued request.
fn selector_refresh_is_superseded(
    latest: &Arc<Mutex<HashMap<RuntimeAgentSelectorRefreshKey, u64>>>,
    key: &RuntimeAgentSelectorRefreshKey,
    generation: u64,
) -> bool {
    latest
        .lock()
        .map(|latest| latest.get(key).is_some_and(|current| *current > generation))
        .unwrap_or(false)
}

impl std::fmt::Debug for RuntimeAgentSelectorRefreshPool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeAgentSelectorRefreshPool")
            .field(
                "started_workers",
                &self.started_workers.load(Ordering::SeqCst),
            )
            .field("live_workers", &self.live_workers.load(Ordering::SeqCst))
            .field("stopped", &self.sender.is_none())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    /// Builds one snapshot whose worker waits until the test releases it.
    ///
    /// Holding a worker inside its walk is what makes pool occupancy
    /// deterministic in these tests; the returned sender releases the gate.
    fn gated_snapshot() -> (RuntimeAgentSelectorRefreshSnapshot, SyncSender<()>) {
        let (release, gate) = std::sync::mpsc::sync_channel(1);
        (
            RuntimeAgentSelectorRefreshSnapshot {
                candidates: Vec::new(),
                user_config_root: None,
                project_root: None,
                issue_database_path: None,
                transcript_store: None,
                session_title_policy: crate::session_title::SessionTitlePolicy::default(),
                test_gate: Some(gate),
                test_claimed: None,
            },
            release,
        )
    }

    /// Builds one refresh key for a pane owned by a fixed test client.
    fn refresh_key(pane_id: &str) -> RuntimeAgentSelectorRefreshKey {
        (ClientId::new('c', 1), pane_id.to_string())
    }

    /// Builds one result channel pair for a submitted request.
    fn result_channel() -> (
        SyncSender<Vec<SelectorExtraCandidate>>,
        Receiver<Vec<SelectorExtraCandidate>>,
    ) {
        std::sync::mpsc::sync_channel(1)
    }

    /// Waits until at least one worker has entered its loop.
    fn wait_for_live_worker(pool: &RuntimeAgentSelectorRefreshPool) {
        for _ in 0..1_000 {
            if pool.live_workers() > 0 {
                std::thread::sleep(Duration::from_millis(50));
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("selector refresh workers did not start");
    }

    /// Waits until the pool has started the expected number of workers.
    fn wait_for_started_workers(pool: &RuntimeAgentSelectorRefreshPool, expected: usize) {
        for _ in 0..1_000 {
            if pool.started_workers() == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!(
            "selector refresh pool started {} workers, expected {expected}",
            pool.started_workers()
        );
    }

    /// Verifies the pool starts exactly the configured workers and never more.
    #[test]
    fn selector_refresh_pool_starts_a_bounded_worker_set() {
        let mut pool = RuntimeAgentSelectorRefreshPool::new();
        wait_for_started_workers(&pool, RUNTIME_AGENT_SELECTOR_REFRESH_WORKERS);
        for index in 0..8 {
            let (sender, _receiver) = result_channel();
            let (snapshot, release) = gated_snapshot();
            let _ = pool.submit(refresh_key(&format!("%{index}")), 1, snapshot, sender);
            drop(release);
        }
        assert_eq!(
            pool.started_workers(),
            RUNTIME_AGENT_SELECTOR_REFRESH_WORKERS,
            "a burst of refreshes must not start more workers"
        );
        pool.shutdown();
        assert_eq!(pool.live_workers(), 0);
    }

    /// Verifies a busy pool reports saturation instead of queueing unbounded work.
    #[test]
    fn selector_refresh_pool_reports_saturation_when_busy() {
        let mut pool = RuntimeAgentSelectorRefreshPool::with_workers(1);
        let (first_sender, _first_receiver) = result_channel();
        let (first_snapshot, release_first) = gated_snapshot();
        assert_eq!(
            pool.submit(refresh_key("%1"), 1, first_snapshot, first_sender),
            RuntimeAgentSelectorRefreshOutcome::Queued
        );
        wait_for_live_worker(&pool);
        let (second_sender, _second_receiver) = result_channel();
        let (second_snapshot, release_second) = gated_snapshot();
        assert_eq!(
            pool.submit(refresh_key("%2"), 1, second_snapshot, second_sender),
            RuntimeAgentSelectorRefreshOutcome::Queued
        );
        let (third_sender, _third_receiver) = result_channel();
        let (third_snapshot, release_third) = gated_snapshot();
        assert_eq!(
            pool.submit(refresh_key("%3"), 1, third_snapshot, third_sender),
            RuntimeAgentSelectorRefreshOutcome::Saturated
        );
        drop(release_first);
        drop(release_second);
        drop(release_third);
        pool.shutdown();
    }

    /// Verifies a superseded generation is skipped before the expensive walk.
    #[test]
    fn selector_refresh_pool_skips_a_superseded_request() {
        let mut pool = RuntimeAgentSelectorRefreshPool::with_workers(1);
        let (blocker_sender, _blocker_receiver) = result_channel();
        let (blocker_snapshot, release_blocker) = gated_snapshot();
        assert_eq!(
            pool.submit(refresh_key("%0"), 1, blocker_snapshot, blocker_sender),
            RuntimeAgentSelectorRefreshOutcome::Queued
        );
        wait_for_live_worker(&pool);
        let (stale_sender, stale_receiver) = result_channel();
        let (stale_snapshot, _release_stale) = gated_snapshot();
        assert_eq!(
            pool.submit(refresh_key("%1"), 1, stale_snapshot, stale_sender),
            RuntimeAgentSelectorRefreshOutcome::Queued
        );
        pool.record_generation(&refresh_key("%1"), 2);
        drop(release_blocker);
        assert_eq!(
            stale_receiver.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Disconnected),
            "a superseded generation must be dropped instead of walked"
        );
        pool.shutdown();
    }

    /// A superseded request cannot consume the test observer for its pane.
    /// A later normal claim for the exact key must still report and complete.
    #[test]
    fn selector_refresh_pool_retains_observer_through_supersession() {
        use std::sync::mpsc::sync_channel;

        let mut pool = RuntimeAgentSelectorRefreshPool::with_workers(1);
        let (blocker_sender, _blocker_result) = result_channel();
        let (mut blocker, unblock) = gated_snapshot();
        let (blocker_claimed, blocker_claim) = sync_channel(1);
        blocker.test_claimed = Some(blocker_claimed);
        assert_eq!(
            pool.submit(refresh_key("%0"), 1, blocker, blocker_sender),
            RuntimeAgentSelectorRefreshOutcome::Queued
        );
        let watchdog = Duration::from_secs(2);
        blocker_claim.recv_timeout(watchdog).unwrap();

        let (claimed, claim) = sync_channel(1);
        let (release, gate) = sync_channel(1);
        let (completed, completion) = sync_channel(1);
        pool.observe_next_refresh_for_tests(claimed, gate, completed);
        let key = refresh_key("%1");
        let (stale_sender, stale_result) = result_channel();
        let (stale, release_stale) = gated_snapshot();
        drop(release_stale);
        assert_eq!(
            pool.submit(key.clone(), 1, stale, stale_sender),
            RuntimeAgentSelectorRefreshOutcome::Queued
        );
        pool.record_generation(&key, 2);
        drop(unblock);
        assert_eq!(
            stale_result.recv_timeout(watchdog),
            Err(RecvTimeoutError::Disconnected)
        );
        assert_eq!(claim.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));

        let (fresh_sender, fresh_result) = result_channel();
        let (fresh, release_fresh) = gated_snapshot();
        drop(release_fresh);
        assert_eq!(
            pool.submit(key.clone(), 2, fresh, fresh_sender),
            RuntimeAgentSelectorRefreshOutcome::Queued
        );
        let observed = claim.recv_timeout(watchdog);
        drop(release);
        assert_eq!(observed.unwrap(), (key, None));
        fresh_result
            .recv_timeout(watchdog)
            .expect("fresh refresh returned");
        completion.recv_timeout(watchdog).unwrap();
        pool.shutdown();
    }

    /// Verifies shutdown waits for a walk already in flight.
    ///
    /// A worker inside its walk observes the stop flag only when the walk
    /// returns, so teardown latency is bounded by one walk per worker rather
    /// than by the pool deciding to abandon work. This pins that behaviour so
    /// a future checkpoint change has to update the test deliberately.
    #[test]
    fn selector_refresh_pool_shutdown_waits_for_an_in_flight_walk() {
        let mut pool = RuntimeAgentSelectorRefreshPool::with_workers(1);
        let (sender, _receiver) = result_channel();
        let (snapshot, release) = gated_snapshot();
        assert_eq!(
            pool.submit(refresh_key("%1"), 1, snapshot, sender),
            RuntimeAgentSelectorRefreshOutcome::Queued
        );
        wait_for_live_worker(&pool);
        let shutdown = std::thread::spawn(move || {
            pool.shutdown();
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !shutdown.is_finished(),
            "shutdown must wait for the walk already in flight"
        );
        drop(release);
        shutdown.join().unwrap();
    }

    #[test]
    fn selector_refresh_pool_shutdown_joins_every_worker() {
        let mut pool = RuntimeAgentSelectorRefreshPool::with_workers(2);
        let (pending_sender, pending_receiver) = result_channel();
        let (pending_snapshot, release_pending) = gated_snapshot();
        assert_eq!(
            pool.submit(refresh_key("%1"), 1, pending_snapshot, pending_sender),
            RuntimeAgentSelectorRefreshOutcome::Queued
        );
        wait_for_live_worker(&pool);
        drop(release_pending);
        pool.shutdown();
        assert_eq!(pool.live_workers(), 0, "teardown joins every worker");
        assert!(
            pending_receiver
                .recv_timeout(Duration::from_secs(1))
                .is_ok()
        );
        let (later_sender, _later_receiver) = result_channel();
        let (later_snapshot, _later_release) = gated_snapshot();
        assert_eq!(
            pool.submit(refresh_key("%2"), 1, later_snapshot, later_sender),
            RuntimeAgentSelectorRefreshOutcome::Stopped
        );
    }
}
