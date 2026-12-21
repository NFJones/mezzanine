//! Server-scoped Cursor persistent-process pairing and detached lifecycle.
//!
//! A verified launch receipt or explicit preexisting no-original marker binds
//! one live Cursor persistent daemon to this Mez server. Successor servers
//! accept the same private evidence so sticky failover preserves one source per
//! Cursor session without a live successor pane. Cursor hooks expose no exact
//! per-request counter schema, so usage remains explicitly unavailable and no
//! expense is fabricated.

use super::external_agents::text;
use super::server_paired::{current_server_instance, peer_uid};
use super::*;
use crate::control::JsonRpcRequest;
use crate::error::MezErrorKind;
use crate::integrations::cursor_topology;
use crate::integrations::harness_pairing::{self, LaunchReceipt, PROTOCOL};
use mez_agent::messaging::AgentPresenceStatus;
use mez_core::ids::{AgentId, PaneId};
use mez_mux::process::ProcessParentIdentity;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const MAX_PAIRED_SOURCES: usize = 128;
const MAX_SESSION_FENCES_PER_DAEMON: usize = 256;
const LEASE_SECONDS: u64 = 60;
const MAX_GENERATIONS: usize = 4096;
const MAX_SEQUENCE: u64 = 9_007_199_254_740_991;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorSourceState {
    protocol: String,
    ended: bool,
    started: bool,
    pairing_generation: u64,
    original_server: Option<String>,
    current_server: Option<String>,
    rehomed: bool,
    topology: Option<String>,
    current_generation: Option<String>,
    seen_generations: BTreeSet<String>,
    status: Option<String>,
    sequence: u64,
    #[serde(default)]
    observer_epoch: u64,
    #[serde(default)]
    background_agent: Option<bool>,
    #[serde(default)]
    composer_mode: Option<String>,
    #[serde(default)]
    stop_loop_count: Option<u64>,
}

impl Default for CursorSourceState {
    fn default() -> Self {
        Self {
            protocol: PROTOCOL.into(),
            ended: false,
            started: false,
            pairing_generation: 0,
            original_server: None,
            current_server: None,
            rehomed: false,
            topology: None,
            current_generation: None,
            seen_generations: BTreeSet::new(),
            status: None,
            sequence: 0,
            observer_epoch: 0,
            background_agent: None,
            composer_mode: None,
            stop_loop_count: None,
        }
    }
}

#[derive(Debug, Clone)]
struct Registration {
    agent_id: AgentId,
    session_id: String,
}

#[derive(Debug)]
pub(super) struct CursorPairedBinding {
    uid: u32,
    root: PathBuf,
    original_server: Option<String>,
    original_pane: Option<String>,
    daemon: ProcessParentIdentity,
    daemon_lifetime: crate::runtime::UnixParentProcess,
    session_id: String,
    route: harness_pairing::PairingState,
    expires_at_unix_seconds: u64,
    retired: bool,
    topology: String,
    registration: Option<Registration>,
    state: CursorSourceState,
}

#[derive(Debug, Default)]
pub(super) struct CursorPairedRegistry {
    pub(super) bindings: BTreeMap<String, CursorPairedBinding>,
    #[cfg(all(test, target_os = "linux"))]
    pub(super) identity_read_fault: Option<CursorIdentityReadFault>,
}

/// Fixture-only fault on the daemon stat read, never on the helper's read.
#[cfg(all(test, target_os = "linux"))]
#[derive(Debug, Clone)]
pub(super) struct CursorIdentityReadFault {
    pub(super) daemon_pid: u32,
    pub(super) stage: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

#[cfg(all(test, target_os = "linux"))]
impl CursorIdentityReadFault {
    fn blocks(&self, pid: u32, precommit: bool) -> bool {
        use std::sync::atomic::Ordering::SeqCst;

        if pid != self.daemon_pid {
            return false;
        }
        // Block two or more attempts at each stage so the fixture can observe
        // retention after the relinker has already received a failed reply.
        let (first, last) = if precommit { (3, 5) } else { (0, 2) };
        let stage = self.stage.load(SeqCst);
        if !(first..=last).contains(&stage) {
            return false;
        }
        if stage < last {
            let _ = self
                .stage
                .compare_exchange(stage, stage + 1, SeqCst, SeqCst);
        }
        true
    }
}

impl CursorPairedBinding {
    /// The helper publishes one owner for the entire daemon before sending any
    /// callback. An old server must hide all of its rows, even where no session
    /// on the successor has reported yet.
    fn has_current_route(&self) -> bool {
        let path = harness_pairing::state_file_path(
            &self.root,
            self.uid,
            self.daemon.process_id,
            self.daemon.start_token,
        );
        matches!(harness_pairing::read_state(&path), Ok(Some(route)) if route == self.route)
    }
}

fn classify_cursor_daemon(daemon_pid: u32) -> Result<&'static str> {
    use cursor_topology::CursorTopology;
    match cursor_topology::observe(daemon_pid)
        .ok_or_else(|| MezError::invalid_state("Cursor daemon topology unreadable"))?
    {
        Some(CursorTopology::Persist) => Ok("persist"),
        Some(CursorTopology::Worker) => Ok("worker"),
        Some(CursorTopology::Acp) => Ok("acp"),
        None => Err(MezError::forbidden(
            "Cursor persistent daemon topology unavailable",
        )),
    }
}

fn verify_cursor_daemon(
    origin: &crate::runtime::UnixOriginProcess,
    read_identity: impl Fn(u32) -> Option<ProcessParentIdentity>,
) -> Result<(ProcessParentIdentity, &'static str)> {
    let read = |pid| {
        read_identity(pid)
            .ok_or_else(|| MezError::invalid_state("Cursor process identity unreadable"))
    };
    let helper = read(origin.identity.process_id)?;
    if helper != origin.identity || helper.parent_process_id == 0 {
        return Err(MezError::forbidden("Cursor helper process changed"));
    }
    let daemon_pid = helper.parent_process_id;
    let daemon = read(daemon_pid)?;
    if daemon.process_id != daemon_pid {
        return Err(MezError::forbidden("Cursor persistent daemon changed"));
    }
    let topology = classify_cursor_daemon(daemon_pid)?;
    if read(origin.identity.process_id)? != helper || read(daemon_pid)? != daemon {
        return Err(MezError::forbidden("Cursor persistent daemon changed"));
    }
    Ok((daemon, topology))
}

fn load_source_state(path: &Path) -> Result<CursorSourceState> {
    let state: CursorSourceState =
        harness_pairing::read_source_state(path, harness_pairing::source_state_limit())?
            .unwrap_or_default();
    if state.protocol != PROTOCOL
        || state.seen_generations.len() > MAX_GENERATIONS
        || state.sequence > MAX_SEQUENCE
        || state.pairing_generation > MAX_SEQUENCE
        || state.observer_epoch > MAX_SEQUENCE
        || state
            .stop_loop_count
            .is_some_and(|count| count > MAX_SEQUENCE)
        || state.composer_mode.as_deref().is_some_and(|mode| {
            mode.is_empty()
                || mode.len() > 32
                || !mode
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        })
        || state.seen_generations.iter().any(|generation| {
            generation.is_empty()
                || generation.len() > 128
                || !generation
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._:-@".contains(&byte))
        })
    {
        return Err(MezError::forbidden(
            "Cursor paired source state unavailable",
        ));
    }
    Ok(state)
}

fn source_owner(
    boot: &str,
    uid: u32,
    root_digest: &str,
    daemon: &ProcessParentIdentity,
    session: &str,
    receipt: Option<&LaunchReceipt>,
) -> String {
    let token_or_no_original = receipt.map_or("no-original", |receipt| receipt.token.as_str());
    let pid = daemon.process_id.to_string();
    let start = daemon.start_token.to_string();
    let uid = uid.to_string();
    harness_pairing::digest(&[
        "cursor-paired-source/1",
        boot,
        &uid,
        root_digest,
        &pid,
        &start,
        session,
        token_or_no_original,
    ])
}

fn parse_optional_event_field<'a>(
    params: &'a serde_json::Value,
    key: &str,
    max: usize,
) -> Result<Option<&'a str>> {
    match params.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value))
            if !value.is_empty()
                && value.len() <= max
                && !value.chars().any(|character| character.is_control()) =>
        {
            Ok(Some(value.as_str()))
        }
        Some(_) => Err(MezError::invalid_args("Cursor paired metadata invalid")),
    }
}

fn valid_generation(generation: &str, session: &str) -> bool {
    !generation.is_empty()
        && generation.len() <= 128
        && generation != session
        && generation
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-@".contains(&byte))
}

impl RuntimeSessionService {
    fn cursor_paired_binding_mut(&mut self, owner: &str) -> Option<&mut CursorPairedBinding> {
        self.control.cursor_paired_mut().bindings.get_mut(owner)
    }

    fn ensure_cursor_registration(&mut self, owner: &str, refresh: bool) -> Result<AgentId> {
        let (pane, session_id) = {
            let binding = self
                .cursor_paired_binding_mut(owner)
                .ok_or_else(|| MezError::invalid_state("Cursor paired binding unavailable"))?;
            if let Some(registration) = &binding.registration {
                let agent_id = registration.agent_id.clone();
                if refresh {
                    self.control.message_service_mut().update_presence(
                        &agent_id,
                        AgentPresenceStatus::Available,
                        current_unix_seconds().saturating_mul(1000),
                    )?;
                }
                return Ok(agent_id);
            }
            (
                PaneId::opaque(format!("cursor-paired-{owner}")),
                binding.session_id.clone(),
            )
        };
        let identity = self
            .control
            .message_service_mut()
            .register_agent_with_objective(
                pane,
                None,
                "external-harness",
                vec!["external-harness".into(), "observational".into()],
                None,
            )?;
        let now = current_unix_seconds();
        self.control.message_service_mut().update_presence(
            &identity.agent_id,
            AgentPresenceStatus::Available,
            now.saturating_mul(1000),
        )?;
        if let Some(binding) = self.cursor_paired_binding_mut(owner) {
            binding.registration = Some(Registration {
                agent_id: identity.agent_id.clone(),
                session_id,
            });
        }
        Ok(identity.agent_id)
    }

    pub(super) fn cursor_paired_observe(
        &mut self,
        request: &JsonRpcRequest,
        connection: &ControlConnectionState,
    ) -> Result<String> {
        self.require_live()?;
        if connection.initialized() {
            return Err(MezError::forbidden(
                "paired Cursor hook requires uninitialized Unix ingress",
            ));
        }
        crate::control::validate_control_method_params_schema(request)?;
        let raw = request.params.as_deref().unwrap_or("{}");
        if raw.len() > 8192 {
            return Err(MezError::invalid_args("paired Cursor params exceed limit"));
        }
        let params = crate::protocol::strict_json::decode(raw.as_bytes())
            .map_err(|_| MezError::invalid_args("paired Cursor params require unique fields"))?;
        if params
            .get("no_original")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(MezError::invalid_args("Cursor no-original marker invalid"));
        }
        let no_original = params
            .get("no_original")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let has_token = params
            .get("launch_token")
            .is_some_and(|value| !value.is_null());
        let token = match (has_token, no_original) {
            (true, false) => Some(text(&params, "launch_token", 64)?),
            (false, true) => None,
            _ => {
                return Err(MezError::invalid_args(
                    "paired Cursor requires a launch token or no-original marker",
                ));
            }
        };
        let pairing_generation = params
            .get("pairing_generation")
            .and_then(serde_json::Value::as_u64)
            .filter(|value| *value > 0 && *value <= MAX_SEQUENCE)
            .ok_or_else(|| MezError::invalid_args("pairing generation unavailable"))?;
        let claimed_server = text(&params, "server_instance", 512)?;
        let server_instance = current_server_instance(self);
        if claimed_server != server_instance {
            return Err(MezError::forbidden("paired server instance unavailable"));
        }
        let uid = peer_uid(connection)?;
        let origin = connection
            .unix_origin()
            .filter(|origin| origin.uid() == uid && origin.writer_confirmed())
            .ok_or_else(|| MezError::forbidden("paired hook writer unavailable"))?
            .clone();
        origin
            .reobserve()
            .map_err(|_| MezError::invalid_state("Cursor writer evidence unavailable"))?;
        let config_root = self
            .integration
            .config_root()
            .ok_or_else(|| MezError::invalid_state("paired Cursor config root unavailable"))?
            .to_path_buf();
        let receipt = token
            .as_deref()
            .map(|token| harness_pairing::read_receipt(&config_root, token))
            .transpose()?;
        if let Some(receipt) = &receipt
            && (receipt.uid != uid || !harness_pairing::same_root(&receipt.root, &config_root))
        {
            return Err(MezError::forbidden("launch receipt owner unavailable"));
        }
        #[cfg(all(test, target_os = "linux"))]
        let identity_read_fault = self.control.cursor_paired().identity_read_fault.clone();
        #[cfg(not(all(test, target_os = "linux")))]
        let read_identity = |_precommit| mez_mux::process::process_parent_identity_for_pid;
        #[cfg(all(test, target_os = "linux"))]
        let read_identity = |precommit| {
            let fault = identity_read_fault.as_ref();
            move |pid| {
                if fault.is_some_and(|fault| fault.blocks(pid, precommit)) {
                    return None;
                }
                mez_mux::process::process_parent_identity_for_pid(pid)
            }
        };
        let (daemon, topology) = verify_cursor_daemon(&origin, read_identity(false))?;
        let session = text(&params, "external_session_id", 128)?;
        if session
            .bytes()
            .any(|byte| !(byte.is_ascii_alphanumeric() || b"._:-@".contains(&byte)))
        {
            return Err(MezError::invalid_args("Cursor session unavailable"));
        }
        let event = text(&params, "event", 32)?;
        if !matches!(
            event.as_str(),
            "sessionStart"
                | "beforeSubmitPrompt"
                | "postToolUse"
                | "preCompact"
                | "afterAgentResponse"
                | "stop"
                | "sessionEnd"
        ) {
            return Err(MezError::invalid_args("Cursor event unavailable"));
        }
        let generation = parse_optional_event_field(&params, "generation_id", 128)?;
        let status = parse_optional_event_field(&params, "status", 16)?;
        let topology_marker = parse_optional_event_field(&params, "composer_mode", 32)?;
        if let Some(mode) = topology_marker
            && !mode
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        {
            return Err(MezError::invalid_args("Cursor composer mode unavailable"));
        }
        let loop_count = match params.get("loop_count") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|count| *count <= MAX_SEQUENCE)
                    .ok_or_else(|| MezError::invalid_args("Cursor stop count unavailable"))?,
            ),
        };
        let background_agent = match params.get("is_background_agent") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::Bool(value)) => Some(*value),
            Some(_) => {
                return Err(MezError::invalid_args(
                    "Cursor background marker unavailable",
                ));
            }
        };
        match event.as_str() {
            "sessionStart" => {
                if generation.is_some() || status.is_some() || loop_count.is_some() {
                    return Err(MezError::invalid_args("Cursor session start invalid"));
                }
            }
            "sessionEnd" => {
                if generation.is_some()
                    || status.is_some()
                    || loop_count.is_some()
                    || params.get("composer_mode").is_some()
                    || background_agent.is_some()
                {
                    return Err(MezError::invalid_args("Cursor session end invalid"));
                }
            }
            "stop" => {
                let generation = generation
                    .ok_or_else(|| MezError::invalid_args("Cursor generation unavailable"))?;
                if !valid_generation(generation, &session) {
                    return Err(MezError::invalid_args("Cursor generation unavailable"));
                }
                if !matches!(status, Some("completed" | "aborted" | "error")) {
                    return Err(MezError::invalid_args("Cursor stop status unavailable"));
                }
                if loop_count.is_none() {
                    return Err(MezError::invalid_args("Cursor stop count unavailable"));
                }
                if params.get("composer_mode").is_some() || background_agent.is_some() {
                    return Err(MezError::invalid_args("Cursor activity cannot select mode"));
                }
            }
            _ => {
                let generation = generation
                    .ok_or_else(|| MezError::invalid_args("Cursor generation unavailable"))?;
                if !valid_generation(generation, &session) {
                    return Err(MezError::invalid_args("Cursor generation unavailable"));
                }
                if status.is_some()
                    || loop_count.is_some()
                    || params.get("composer_mode").is_some()
                    || background_agent.is_some()
                {
                    return Err(MezError::invalid_args("Cursor activity metadata invalid"));
                }
            }
        }

        let _transaction = harness_pairing::try_route_lock(&config_root, uid, &daemon)?
            .ok_or_else(|| MezError::rate_limited("Cursor route transaction busy"))?;
        let root_digest = harness_pairing::root_digest(&config_root);
        let route = harness_pairing::read_state(&harness_pairing::state_file_path(
            &config_root,
            uid,
            daemon.process_id,
            daemon.start_token,
        ))?
        .ok_or_else(|| MezError::forbidden("Cursor daemon route unavailable"))?;
        let association_matches = if let Some(receipt) = &receipt {
            !route.no_original
                && route.token == receipt.token
                && route.original_server == receipt.original_server
                && route.original_socket == receipt.original_socket
        } else {
            route.no_original
                && route.token
                    == harness_pairing::cursor_no_original_token(&root_digest, uid, &daemon)
                && route.original_server == "no-original"
                && route.original_socket.is_empty()
        };
        if !association_matches
            || route.daemon_pid != daemon.process_id
            || route.daemon_start_token != daemon.start_token
            || route.current_server.as_deref() != Some(server_instance.as_str())
            || route.current_socket.as_deref().map(Path::new) != Some(self.session.socket_path())
            || route.generation != pairing_generation
        {
            return Err(MezError::conflict("Cursor daemon route changed"));
        }
        let boot = crate::host::native_clock::native_boot_uuid()
            .ok_or_else(|| MezError::invalid_state("paired native boot identity unavailable"))?;
        let owner = source_owner(
            &boot,
            uid,
            &root_digest,
            &daemon,
            &session,
            receipt.as_ref(),
        );
        let state_path = harness_pairing::cursor_source_state_path(
            &config_root,
            uid,
            &daemon,
            &owner,
            MAX_SESSION_FENCES_PER_DAEMON,
        )?;
        let mut state = load_source_state(&state_path)?;
        if state.pairing_generation > pairing_generation {
            return Err(MezError::new(
                MezErrorKind::Conflict,
                "Cursor paired source generation is stale",
            ));
        }
        if state.pairing_generation == pairing_generation
            && state
                .current_server
                .as_deref()
                .is_some_and(|current| current != server_instance)
        {
            return Err(MezError::new(
                MezErrorKind::Conflict,
                "Cursor paired source is paired to another server",
            ));
        }
        let expected_original = receipt
            .as_ref()
            .map(|receipt| receipt.original_server.clone());
        let fresh =
            state.pairing_generation == 0 && !state.started && !state.ended && state.sequence == 0;
        if fresh {
            state.original_server = expected_original.clone();
        } else if state.original_server != expected_original {
            return Err(MezError::forbidden("Cursor paired source changed"));
        }
        if let Some(existing_topology) = &state.topology
            && existing_topology != topology
        {
            return Err(MezError::forbidden("Cursor paired topology changed"));
        }
        let now = current_unix_seconds();
        let projection_full = !self.control.cursor_paired().bindings.contains_key(&owner)
            && self.control.cursor_paired().bindings.len() >= MAX_PAIRED_SOURCES;
        if projection_full && event == "sessionStart" && !state.started && !state.ended {
            // Settle this callback as a gap, not a retryable FIFO head that
            // prevents already-admitted sessions from reaching Stop or End.
            return Err(MezError::conflict(
                "paired Cursor source capacity unavailable",
            ));
        }
        if let Some(binding) = self.control.cursor_paired().bindings.get(&owner)
            && (binding.uid != uid
                || !harness_pairing::same_root(&binding.root.to_string_lossy(), &config_root)
                || binding.daemon.process_id != daemon.process_id
                || binding.daemon.start_token != daemon.start_token
                || binding.session_id != session
                || binding.route.generation > pairing_generation)
        {
            return Err(MezError::forbidden("paired Cursor source changed"));
        }
        if self
            .control
            .cursor_paired()
            .bindings
            .iter()
            .any(|(other, binding)| {
                other != &owner
                    && !binding.retired
                    && binding.uid == uid
                    && harness_pairing::same_root(&binding.root.to_string_lossy(), &config_root)
                    && binding.daemon.process_id == daemon.process_id
                    && binding.daemon.start_token == daemon.start_token
                    && binding.session_id == session
            })
        {
            return Err(MezError::new(
                MezErrorKind::Conflict,
                "Cursor paired source already active",
            ));
        }

        // Cursor sends no distinct claim identity on SessionEnd. Reusing an
        // ended session ID within this daemon would let a delayed release
        // retire the replacement, so keep the tombstone for this incarnation.
        if event != "sessionEnd" && (state.ended || (event != "sessionStart" && !state.started)) {
            return Err(MezError::new(
                MezErrorKind::Conflict,
                "Cursor paired session unavailable",
            ));
        }
        if state.pairing_generation != pairing_generation {
            state.observer_epoch = state
                .observer_epoch
                .checked_add(1)
                .filter(|epoch| *epoch <= MAX_SEQUENCE)
                .ok_or_else(|| MezError::invalid_state("Cursor observer epoch exhausted"))?;
        }
        if state.observer_epoch == 0 {
            state.observer_epoch = 1;
        }
        let rehomed = match state.original_server.as_deref() {
            Some(original) => original != server_instance,
            None => pairing_generation > 1,
        };
        state.pairing_generation = pairing_generation;
        state.current_server = Some(server_instance.clone());
        state.rehomed = rehomed;
        state.topology = Some(topology.to_string());
        let mut changed = false;
        match event.as_str() {
            "sessionStart" => {
                if !state.started {
                    state.started = true;
                    state.status = Some("ready".into());
                    state.background_agent = background_agent;
                    state.composer_mode = topology_marker.map(str::to_owned);
                }
            }
            "sessionEnd" => {
                // Also fence a late start if the end is the first observation.
                // Replays pass through commit so an earlier ambiguous write
                // cannot produce an ACK without finishing local retirement.
                changed = state.started;
                state.ended = true;
                state.started = false;
                state.status = Some("complete".into());
            }
            lifecycle => {
                let generation = generation.unwrap_or_default();
                if lifecycle == "beforeSubmitPrompt" {
                    if state.current_generation.as_deref() == Some(generation) {
                        changed = false;
                    } else if state.seen_generations.contains(generation) {
                        return Err(MezError::new(
                            MezErrorKind::Conflict,
                            "Cursor generation retired",
                        ));
                    } else if state.seen_generations.len() >= MAX_GENERATIONS {
                        // This session cannot reclaim generation fences. Settle
                        // this callback without blocking its Stop or End.
                        return Err(MezError::conflict(
                            "Cursor generation fence capacity unavailable",
                        ));
                    } else {
                        state.seen_generations.insert(generation.to_string());
                        state.current_generation = Some(generation.to_string());
                        state.status = Some("running".into());
                        state.stop_loop_count = None;
                        state.sequence = state
                            .sequence
                            .checked_add(1)
                            .filter(|n| *n <= MAX_SEQUENCE)
                            .ok_or_else(|| MezError::invalid_state("Cursor sequence exhausted"))?;
                        changed = true;
                    }
                } else {
                    if state.current_generation.as_deref() != Some(generation) {
                        return Err(MezError::new(
                            MezErrorKind::Conflict,
                            "Cursor current generation unavailable",
                        ));
                    }
                    if matches!(
                        state.status.as_deref(),
                        Some("ready" | "interrupted" | "failed")
                    ) {
                        changed = false;
                    } else {
                        let next = if lifecycle == "stop" {
                            match status {
                                Some("completed") => "ready",
                                Some("aborted") => "interrupted",
                                Some("error") => "failed",
                                _ => {
                                    return Err(MezError::invalid_args(
                                        "Cursor Stop status unavailable",
                                    ));
                                }
                            }
                        } else {
                            "running"
                        };
                        if state.status.as_deref() != Some(next) {
                            state.status = Some(next.into());
                            if lifecycle == "stop" {
                                state.stop_loop_count = loop_count;
                            }
                            state.sequence = state
                                .sequence
                                .checked_add(1)
                                .filter(|n| *n <= MAX_SEQUENCE)
                                .ok_or_else(|| {
                                    MezError::invalid_state("Cursor sequence exhausted")
                                })?;
                            changed = true;
                        }
                    }
                }
            }
        }
        // Recheck native writer and daemon immediately before the durable commit.
        // Daemon reparenting is allowed; changing its incarnation or mode is not.
        origin
            .reobserve()
            .map_err(|_| MezError::invalid_state("Cursor writer evidence unavailable"))?;
        let (observed_daemon, observed_topology) =
            verify_cursor_daemon(&origin, read_identity(true))?;
        let daemon_lifetime = origin
            .capture_parent()
            .map_err(|_| MezError::invalid_state("Cursor paired daemon lifetime unavailable"))?;
        if observed_daemon.process_id != daemon.process_id
            || observed_daemon.start_token != daemon.start_token
            || daemon_lifetime.identity.process_id != daemon.process_id
            || daemon_lifetime.identity.start_token != daemon.start_token
            || observed_topology != topology
        {
            return Err(MezError::forbidden(
                "Cursor paired daemon changed during settlement",
            ));
        }
        let launch = harness_pairing::observed_launch_envelope(daemon.process_id)?;
        let launch_matches = match (launch, &receipt) {
            (None, None) => true,
            (Some(launch), Some(receipt)) => {
                harness_pairing::same_root(&launch.root, &config_root)
                    && launch.token == receipt.token
                    && launch.original_server == receipt.original_server
                    && launch.original_socket == receipt.original_socket
                    && launch.session == receipt.session
                    && launch.window == receipt.window
                    && launch.pane == receipt.pane
            }
            _ => false,
        };
        if !launch_matches {
            return Err(MezError::forbidden(
                "Cursor daemon launch association changed",
            ));
        }
        if !daemon_lifetime.is_live() {
            return Err(MezError::invalid_state(
                "Cursor paired daemon lifetime unavailable",
            ));
        }
        origin
            .reobserve()
            .map_err(|_| MezError::invalid_state("Cursor writer evidence unavailable"))?;
        harness_pairing::write_source_state(&state_path, &state)?;

        let mut response = if state.ended {
            self.retire_cursor_paired_source(&owner);
            serde_json::json!({"retired": true, "changed": changed, "sequence": state.sequence})
        } else if projection_full {
            // The shared session was already admitted. Settle its lifecycle
            // without allocating a local row; a later callback can adopt it.
            serde_json::json!({
                "protocol": "external-agent/1",
                "paired": true,
                "observed": true,
                "registered": false,
                "changed": changed,
                "sequence": state.sequence,
            })
        } else {
            // A replay-inert callback may still adopt an active session on the
            // successor after durable handoff. On the same route, replay and
            // late post-Stop observations do not renew an existing lease.
            // A newer committed sequence also repairs a lost local projection
            // after an ambiguous durable write.
            let previous = self.control.cursor_paired().bindings.get(&owner);
            let refresh = previous.is_none_or(|binding| {
                binding.route != route
                    || binding.registration.is_none()
                    || binding.state.sequence < state.sequence
            });
            let expires = if refresh {
                now.saturating_add(LEASE_SECONDS)
            } else {
                previous.map_or(0, |binding| binding.expires_at_unix_seconds)
            };
            let sequence = state.sequence;
            let epoch = state.observer_epoch;
            let registration = self
                .cursor_paired_binding_mut(&owner)
                .and_then(|binding| binding.registration.take());
            self.control.cursor_paired_mut().bindings.insert(
                owner.clone(),
                CursorPairedBinding {
                    uid,
                    root: config_root,
                    original_server: expected_original,
                    original_pane: receipt.as_ref().map(|receipt| receipt.pane.clone()),
                    daemon: observed_daemon,
                    daemon_lifetime,
                    session_id: session.clone(),
                    route,
                    expires_at_unix_seconds: expires,
                    retired: false,
                    topology: topology.into(),
                    registration,
                    state,
                },
            );
            let agent_id = self.ensure_cursor_registration(&owner, refresh)?;
            if event == "sessionStart" {
                serde_json::json!({
                    "protocol": "external-agent/1",
                    "registered": true,
                    "accepted": true,
                    "controls": [],
                    "paired": true,
                    "agent_id": agent_id.as_str(),
                    "generation": 1,
                    "external_session_id": session,
                    "usage": "unavailable-counter-schema",
                    "observer_transport": "paired-server",
                    "observer_epoch": epoch,
                    "observer_instance": "cursor-paired-server-1",
                    "observer_witness": harness_pairing::digest(&["cursor-paired-witness/1", &owner, &server_instance]),
                    "current_server": server_instance,
                    "rehomed": rehomed,
                    "topology": topology,
                    "pairing_generation": pairing_generation,
                    "expires_at_unix_seconds": expires,
                    "lease_seconds": LEASE_SECONDS,
                })
            } else {
                serde_json::json!({
                    "observed": true,
                    "changed": changed,
                    "sequence": sequence,
                })
            }
        };
        if let Some(object) = response.as_object_mut() {
            object.insert("server_instance".into(), server_instance.into());
            object.insert("pairing_generation".into(), pairing_generation.into());
            object.insert("external_session_id".into(), session.into());
            object.insert("event".into(), event.into());
            if let Some(generation) = generation {
                object.insert("generation_id".into(), generation.into());
            }
            object.insert(
                "original_server".into(),
                receipt
                    .as_ref()
                    .map(|receipt| receipt.original_server.clone())
                    .unwrap_or_else(|| "no-original".into())
                    .into(),
            );
            object.insert("no_original".into(), receipt.is_none().into());
        }
        Ok(response.to_string())
    }

    fn retire_cursor_paired_registration(&mut self, owner: &str) {
        let registration = self
            .control
            .cursor_paired_mut()
            .bindings
            .get_mut(owner)
            .and_then(|binding| binding.registration.take());
        if let Some(registration) = registration {
            self.control
                .message_service_mut()
                .retire_observational_identity(&registration.agent_id);
        }
    }

    pub(super) fn retire_cursor_paired_source(&mut self, owner: &str) {
        self.retire_cursor_paired_registration(owner);
        if let Some(binding) = self.cursor_paired_binding_mut(owner) {
            binding.retired = true;
        }
    }

    pub(super) fn cleanup_cursor_paired(&mut self) -> usize {
        self.cleanup_cursor_paired_at(current_unix_seconds())
    }

    pub(super) fn cleanup_cursor_paired_at(&mut self, now: u64) -> usize {
        let expired = self
            .control
            .cursor_paired()
            .bindings
            .iter()
            .filter_map(|(owner, binding)| {
                let route_lost = !binding.has_current_route();
                let dead = binding.daemon_lifetime.has_exited();
                let retire = binding.retired || dead || route_lost;
                let idle =
                    binding.expires_at_unix_seconds != 0 && binding.expires_at_unix_seconds <= now;
                (retire || idle).then_some((owner.clone(), retire, dead))
            })
            .collect::<Vec<_>>();
        let changed = expired.len();
        for (owner, retire, dead) in expired {
            if !retire {
                // Silence expires telemetry, not a verified live daemon's
                // session. A fresh observation can refresh this same identity.
                let registration = self.cursor_paired_binding_mut(&owner).and_then(|binding| {
                    binding.expires_at_unix_seconds = 0;
                    binding
                        .registration
                        .as_ref()
                        .map(|reg| reg.agent_id.clone())
                });
                if let Some(agent_id) = registration {
                    let _ = self.control.message_service_mut().update_presence(
                        &agent_id,
                        AgentPresenceStatus::Offline,
                        now.saturating_mul(1000),
                    );
                }
                continue;
            }
            if dead && let Some(binding) = self.cursor_paired_binding_mut(&owner) {
                harness_pairing::groom_exited_pairing_incarnation(
                    &binding.root,
                    binding.uid,
                    binding.daemon.process_id,
                    binding.daemon.start_token,
                );
            }
            self.retire_cursor_paired_source(&owner);
        }
        self.control
            .cursor_paired_mut()
            .bindings
            .retain(|_, binding| !binding.retired);
        changed
    }

    pub(super) fn cursor_paired_cleanup_needed(&self) -> bool {
        !self.control.cursor_paired().bindings.is_empty()
    }

    pub(super) fn retire_all_cursor_paired_sources(&mut self) {
        let owners = self
            .control
            .cursor_paired()
            .bindings
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for owner in owners {
            self.retire_cursor_paired_source(&owner);
        }
        self.control.cursor_paired_mut().bindings.clear();
    }

    pub(super) fn cursor_paired_rows(&self) -> Vec<serde_json::Value> {
        let now = current_unix_seconds();
        let current_server = current_server_instance(self);
        self.control
            .cursor_paired()
            .bindings
            .iter()
            .filter_map(|(owner, binding)| {
                let registration = binding.registration.as_ref()?;
                if binding.retired
                    || binding.expires_at_unix_seconds <= now
                    || !binding.has_current_route()
                    || !binding.daemon_lifetime.is_live()
                {
                    return None;
                }
                let rehomed = match binding.original_server.as_deref() {
                    Some(original) => original != current_server,
                    None => binding.state.rehomed,
                };
                let pairing_state = if rehomed {
                    "rehomed"
                } else if binding.original_server.is_none() {
                    "no-original"
                } else {
                    "paired-original"
                };
                Some(serde_json::json!({
                    "agent_id": registration.agent_id.as_str(),
                    "pane_id": binding.original_pane,
                    "original_pane_id": binding.original_pane,
                    "window_id": null,
                    "kind": "primary",
                    "harness": "cursor",
                    "harness_version": "best-effort",
                    "display_name": "Cursor",
                    "objective": null,
                    "generation": 1,
                    "external_session_id": registration.session_id,
                    "status": binding.state.status.as_deref().unwrap_or("ready"),
                    "status_source": "external-reported",
                    "telemetry_health": "paired",
                    "usage_coverage": "unavailable-counter-schema",
                    "presence_source": "server-paired-telemetry-lease",
                    "controls": [],
                    "native": false,
                    "source_scope": "server",
                    "paired_source_id": owner,
                    "topology": binding.topology,
                    "no_original": binding.original_server.is_none(),
                    "paired_original_server": binding
                        .original_server
                        .as_deref()
                        .unwrap_or("no-original"),
                    "paired_current_server": current_server,
                    "rehomed": rehomed,
                    "pairing_state": pairing_state,
                    "pairing_generation": binding.route.generation,
                    "observer_epoch": binding.state.observer_epoch,
                    "background_agent": binding.state.background_agent,
                    "composer_mode": binding.state.composer_mode,
                    "stop_loop_count": binding.state.stop_loop_count,
                }))
            })
            .collect()
    }
}
