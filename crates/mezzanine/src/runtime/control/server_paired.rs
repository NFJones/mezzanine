//! Server-scoped Codex app-server pairing and shared-ledger accounting.
//!
//! A verified launch receipt binds a persistent Codex app-server incarnation to
//! the local Mez server that originally launched its pane. Successor servers
//! accept the same private receipt and source witness, so sticky failover keeps
//! one canonical source/request identity without a live successor pane row.

use super::external_agents::text;
use super::*;
use crate::control::AuthenticatedPeer;
use crate::control::JsonRpcRequest;
use crate::error::MezErrorKind;
use crate::integrations::harness_pairing::{self, LaunchReceipt, PROTOCOL};
use crate::storage::token_usage::{
    ExternalCounters, ExternalUsageReport, NativeSourceKind, NativeSourceWitness, TokenUsageStore,
    accounting_origin_for_root, native_accounting_source_key,
};
use mez_agent::ModelTokenUsageKey;
use mez_agent::messaging::AgentPresenceStatus;
use mez_core::ids::{AgentId, PaneId};
use mez_mux::process::ProcessParentIdentity;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const MAX_PAIRED_SOURCES: usize = 128;
const LEASE_SECONDS: u64 = 60;
const MAX_TURNS: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceState {
    protocol: String,
    ended: bool,
    started: bool,
    reports_seen: bool,
    turns_seen: BTreeSet<String>,
    children: BTreeMap<String, PairedChild>,
    model_custody: BTreeMap<String, PairedCustody>,
    poisoned: BTreeSet<String>,
    current_session: Option<String>,
    current_turn: Option<String>,
    turn_state: Option<String>,
    presentation_seq: u64,
    last_state: Option<String>,
    gaps: BTreeSet<String>,
}

impl Default for SourceState {
    fn default() -> Self {
        Self {
            protocol: PROTOCOL.into(),
            ended: false,
            started: false,
            reports_seen: false,
            turns_seen: BTreeSet::new(),
            children: BTreeMap::new(),
            model_custody: BTreeMap::new(),
            poisoned: BTreeSet::new(),
            current_session: None,
            current_turn: None,
            turn_state: None,
            presentation_seq: 0,
            last_state: None,
            gaps: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PairedChild {
    initial_turn: String,
    current_turn: String,
    seen_turns: BTreeSet<String>,
    last_stop: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PairedCustody {
    marker: String,
    writer_pid: u32,
    writer_start_token: u64,
}

#[derive(Debug, Clone)]
struct Registration {
    agent_id: AgentId,
    session_id: String,
    display_name: String,
}

#[derive(Debug)]
pub(super) struct PairedBinding {
    uid: u32,
    owner: String,
    root: PathBuf,
    original_server: String,
    original_pane: String,
    daemon: ProcessParentIdentity,
    session_id: String,
    generation: u64,
    pairing_generation: u64,
    expires_at_unix_seconds: u64,
    retired: bool,
    registration: Option<Registration>,
    state: SourceState,
}

#[derive(Debug, Default)]
pub(super) struct ServerPairedRegistry {
    pub(super) bindings: BTreeMap<String, PairedBinding>,
}

impl ServerPairedRegistry {
    fn next_generation(&self, owner: &str) -> u64 {
        self.bindings
            .get(owner)
            .map_or(1, |binding| binding.generation.saturating_add(1))
    }
}

pub(super) fn current_server_instance(service: &RuntimeSessionService) -> String {
    let pid = std::process::id();
    let start = harness_pairing::current_process_start_token(pid);
    harness_pairing::server_instance_id(
        pid,
        start,
        &service.session.id.to_string(),
        service.session.created_at_unix_seconds(),
    )
}

pub(super) fn peer_uid(connection: &ControlConnectionState) -> Result<u32> {
    match connection.authenticated_peer() {
        Some(AuthenticatedPeer::UnixUser { uid }) => Ok(*uid),
        _ => Err(MezError::forbidden("paired hook requires Unix transport")),
    }
}

pub(super) fn verify_receipt(
    service: &RuntimeSessionService,
    connection: &ControlConnectionState,
    token: &str,
) -> Result<(u32, LaunchReceipt)> {
    let uid = peer_uid(connection)?;
    let origin = connection
        .unix_origin()
        .filter(|origin| origin.uid() == uid && origin.writer_confirmed())
        .ok_or_else(|| MezError::forbidden("paired hook writer unavailable"))?;
    origin
        .reobserve()
        .map_err(|_| MezError::forbidden("paired hook writer changed"))?;
    let config_root = service
        .integration
        .config_root()
        .ok_or_else(|| MezError::forbidden("paired server config root unavailable"))?;
    let receipt = harness_pairing::read_receipt(config_root, token)?;
    if receipt.uid != uid || !harness_pairing::same_root(&receipt.root, config_root) {
        return Err(MezError::forbidden("launch receipt owner unavailable"));
    }
    Ok((uid, receipt))
}

/// Verifies same-UID Unix writer evidence without a launch receipt. Used only
/// for the explicit no-original pairing fallback; it grants no source authority.
pub(super) fn verify_no_original_ingress(
    service: &RuntimeSessionService,
    connection: &ControlConnectionState,
) -> Result<u32> {
    let uid = peer_uid(connection)?;
    let origin = connection
        .unix_origin()
        .filter(|origin| origin.uid() == uid && origin.writer_confirmed())
        .ok_or_else(|| MezError::forbidden("paired hook writer unavailable"))?;
    origin
        .reobserve()
        .map_err(|_| MezError::forbidden("paired hook writer changed"))?;
    service
        .integration
        .config_root()
        .ok_or_else(|| MezError::forbidden("paired server config root unavailable"))?;
    Ok(uid)
}

fn verify_codex_daemon(
    origin: &crate::runtime::UnixOriginProcess,
) -> Result<ProcessParentIdentity> {
    let helper = mez_mux::process::process_parent_identity_for_pid(origin.identity.process_id)
        .ok_or_else(|| MezError::forbidden("Codex helper process unavailable"))?;
    if helper.process_id != origin.identity.process_id
        || helper.start_token != origin.identity.start_token
        || helper.parent_process_id == 0
    {
        return Err(MezError::forbidden("Codex helper process changed"));
    }
    let daemon_pid = helper.parent_process_id;
    let daemon = mez_mux::process::process_parent_identity_for_pid(daemon_pid)
        .ok_or_else(|| MezError::forbidden("Codex daemon unavailable"))?;
    if daemon.process_id != daemon_pid {
        return Err(MezError::forbidden("Codex daemon changed"));
    }
    let refused = mez_mux::process::process_argument_refusal_for_pid(
        daemon_pid,
        crate::integrations::bootstrap::codex::topology::shared_server,
    )
    .ok_or_else(|| MezError::forbidden("Codex daemon topology unavailable"))?;
    if !refused {
        return Err(MezError::forbidden(
            "Codex paired hook requires app-server daemon",
        ));
    }
    Ok(daemon)
}

fn source_owner(
    service: &RuntimeSessionService,
    uid: u32,
    receipt: &LaunchReceipt,
    daemon: &ProcessParentIdentity,
) -> Result<(PathBuf, String, TokenUsageStore)> {
    let root = service
        .integration
        .config_root()
        .ok_or_else(|| MezError::invalid_state("paired accounting config root unavailable"))?
        .to_path_buf();
    let boot = crate::host::native_clock::native_boot_uuid()
        .ok_or_else(|| MezError::invalid_state("paired native boot identity unavailable"))?;
    let key = native_accounting_source_key(
        "codex",
        NativeSourceWitness {
            boot: &boot,
            uid,
            root: (
                receipt.original_server_pid,
                receipt.original_server_start_token,
            ),
            producer: (daemon.process_id, 0, daemon.start_token),
            kind: NativeSourceKind::CuratedCreator,
            session: &receipt.pane,
        },
    )?;
    let store = service
        .persistence
        .cloned_token_usage_store()
        .ok_or_else(|| MezError::invalid_state("durable external accounting unavailable"))?;
    let owner = store.external_source_owner(&key)?;
    Ok((root, owner, store))
}

fn load_source_state(root: &Path, owner: &str) -> Result<(PathBuf, SourceState)> {
    let path = harness_pairing::source_state_path(root, owner);
    let state: SourceState =
        harness_pairing::read_source_state(&path, harness_pairing::source_state_limit())?
            .unwrap_or_default();
    if state.protocol != PROTOCOL
        || state.turns_seen.len() > MAX_TURNS
        || state.children.len() > 128
        || state.model_custody.len() > MAX_TURNS
        || state.poisoned.len() > MAX_TURNS
        || state
            .children
            .values()
            .map(|child| child.seen_turns.len())
            .sum::<usize>()
            > MAX_TURNS
    {
        return Err(MezError::forbidden("paired source state unavailable"));
    }
    Ok((path, state))
}

fn report_gap(state: &mut SourceState, path: &Path, gap: &str) -> Result<()> {
    state.gaps.insert(gap.into());
    harness_pairing::write_source_state(path, state)
}

fn parse_identifier(value: &serde_json::Value, key: &str, max: usize) -> Result<String> {
    text(value, key, max)
}

fn parse_optional_identifier(
    value: &serde_json::Value,
    key: &str,
    max: usize,
) -> Result<Option<String>> {
    match value.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(_) => Ok(Some(text(value, key, max)?)),
    }
}

fn parse_counters(value: &serde_json::Value) -> Result<Option<ExternalCounters>> {
    match value.get("counters") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(_) => {
            let counters: ExternalCounters = serde_json::from_value(value["counters"].clone())
                .map_err(|_| MezError::invalid_args("Codex counters invalid"))?;
            counters.validate()?;
            Ok(Some(counters))
        }
    }
}

fn project_origin_for_hook(
    service: &RuntimeSessionService,
    helper_pid: u32,
) -> crate::storage::token_usage::AccountingOrigin {
    let cwd = mez_mux::process::current_working_directory_for_pid(helper_pid)
        .and_then(|cwd| std::fs::canonicalize(cwd).ok());
    let root = cwd.as_ref().and_then(|cwd| {
        service.integration.project_trust_store().and_then(|trust| {
            crate::security::project::resolve_canonical_project_trust_provenance(trust, cwd)
                .trusted_root()
                .map(std::path::Path::to_path_buf)
        })
    });
    accounting_origin_for_root(root.as_deref(), service.persistence.accounting_projects())
}

fn request_marker(
    owner: &str,
    session: &str,
    turn: &str,
    daemon: &ProcessParentIdentity,
    writer_pid: u32,
    writer_start_token: u64,
) -> String {
    harness_pairing::digest(&[
        "codex-paired-model-request/1",
        owner,
        session,
        turn,
        &daemon.process_id.to_string(),
        &daemon.start_token.to_string(),
        &writer_pid.to_string(),
        &writer_start_token.to_string(),
    ])
}

fn update_binding_presentation(binding: &mut PairedBinding, state_name: &str) -> Result<u64> {
    let changed = binding.state.last_state.as_deref() != Some(state_name);
    if changed {
        binding.state.presentation_seq = binding
            .state
            .presentation_seq
            .checked_add(1)
            .ok_or_else(|| MezError::invalid_state("paired presentation sequence exhausted"))?;
        binding.state.last_state = Some(state_name.into());
    }
    Ok(binding.state.presentation_seq)
}

impl RuntimeSessionService {
    fn paired_binding_mut(&mut self, owner: &str) -> Option<&mut PairedBinding> {
        self.control.server_paired_mut().bindings.get_mut(owner)
    }

    fn ensure_registration_for(&mut self, owner: &str) -> Result<AgentId> {
        let (existing, pane, session_id) = {
            let binding = self
                .paired_binding_mut(owner)
                .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
            if let Some(registration) = &binding.registration {
                return Ok(registration.agent_id.clone());
            }
            (
                false,
                PaneId::opaque(format!(
                    "server-paired-{}",
                    &binding.owner[..binding.owner.len().min(16)]
                )),
                binding.session_id.clone(),
            )
        };
        debug_assert!(!existing);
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
        if let Some(binding) = self.paired_binding_mut(owner) {
            binding.registration = Some(Registration {
                agent_id: identity.agent_id.clone(),
                session_id,
                display_name: "Codex".into(),
            });
        }
        Ok(identity.agent_id)
    }

    pub(super) fn pairing_probe(
        &mut self,
        params: &serde_json::Value,
        connection: &ControlConnectionState,
    ) -> Result<String> {
        self.require_live()?;
        if connection.initialized() {
            return Err(MezError::forbidden(
                "pairing probe requires uninitialized Unix ingress",
            ));
        }
        let config_root = self
            .integration
            .config_root()
            .ok_or_else(|| MezError::forbidden("paired server config root unavailable"))?;
        let no_original = params
            .get("no_original")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let has_token = params
            .get("launch_token")
            .is_some_and(|value| !value.is_null());
        let (original_server, original_socket) = match (has_token, no_original) {
            (true, false) => {
                let token = parse_identifier(params, "launch_token", 64)?;
                let (_uid, receipt) = verify_receipt(self, connection, &token)?;
                (receipt.original_server, receipt.original_socket)
            }
            (false, true) => {
                let _uid = verify_no_original_ingress(self, connection)?;
                (
                    current_server_instance(self),
                    self.session.socket_path().to_string_lossy().into_owned(),
                )
            }
            _ => {
                return Err(MezError::invalid_args(
                    "pairing probe requires a launch token or no-original marker",
                ));
            }
        };
        Ok(serde_json::json!({
            "protocol": PROTOCOL,
            "server_instance": current_server_instance(self),
            "original_server": original_server,
            "original_socket": original_socket,
            "created_at_unix_seconds": self.session.created_at_unix_seconds(),
            "started_at_unix_seconds": self.session.started_at_unix_seconds(),
            "session_id": self.session.id.to_string(),
            "last_attach_at_unix_seconds": self.session.last_attach_at_unix_seconds(),
            "config_root_digest": harness_pairing::root_digest(config_root),
        })
        .to_string())
    }

    pub(super) fn cleanup_server_paired(&mut self) {
        let now = current_unix_seconds();
        let expired = self
            .control
            .server_paired()
            .bindings
            .iter()
            .filter_map(|(owner, binding)| {
                let dead =
                    mez_mux::process::process_parent_identity_for_pid(binding.daemon.process_id)
                        .is_none_or(|identity| {
                            identity.process_id != binding.daemon.process_id
                                || identity.start_token != binding.daemon.start_token
                        });
                (binding.retired || binding.expires_at_unix_seconds <= now || dead).then_some((
                    owner.clone(),
                    dead,
                    binding.root.clone(),
                    binding.uid,
                    binding.daemon.process_id,
                    binding.daemon.start_token,
                ))
            })
            .collect::<Vec<_>>();
        for (owner, dead, root, uid, daemon_pid, daemon_start) in expired {
            self.retire_server_paired_source(&owner);
            if dead {
                let spool = harness_pairing::spool_directory(&root, uid, daemon_pid, daemon_start);
                if spool.exists() {
                    let _ = std::fs::remove_dir_all(spool);
                }
                let state = harness_pairing::source_state_path(&root, &owner);
                if state.exists() {
                    let _ = std::fs::remove_file(state);
                }
            }
        }
        self.control
            .server_paired_mut()
            .bindings
            .retain(|_, binding| !binding.retired);
    }

    pub(super) fn retire_server_paired_source(&mut self, owner: &str) {
        let registration = self
            .control
            .server_paired_mut()
            .bindings
            .get_mut(owner)
            .and_then(|binding| {
                binding.retired = true;
                binding.registration.take()
            });
        if let Some(registration) = registration {
            self.control
                .message_service_mut()
                .retire_observational_identity(&registration.agent_id);
        }
    }

    fn retire_server_paired_registration(&mut self, owner: &str) {
        let registration = self
            .control
            .server_paired_mut()
            .bindings
            .get_mut(owner)
            .and_then(|binding| binding.registration.take());
        if let Some(registration) = registration {
            self.control
                .message_service_mut()
                .retire_observational_identity(&registration.agent_id);
        }
    }

    pub(super) fn server_paired_rows(&self) -> Vec<serde_json::Value> {
        let now = current_unix_seconds();
        self.control
            .server_paired()
            .bindings
            .values()
            .filter_map(|binding| {
                let registration = binding.registration.as_ref()?;
                if binding.retired
                    || binding.expires_at_unix_seconds <= now
                    || mez_mux::process::process_parent_identity_for_pid(binding.daemon.process_id)
                        .is_none_or(|identity| {
                            identity.process_id != binding.daemon.process_id
                                || identity.start_token != binding.daemon.start_token
                        })
                {
                    return None;
                }
                let current_server = current_server_instance(self);
                let rehomed = binding.original_server != current_server;
                let coverage = binding
                    .state
                    .gaps
                    .iter()
                    .next()
                    .map(String::as_str)
                    .unwrap_or(if binding.state.reports_seen {
                        "request-bound-external-reported"
                    } else {
                        "unavailable-source-continuity"
                    });
                Some(serde_json::json!({
                    "agent_id": registration.agent_id.as_str(),
                    "pane_id": binding.original_pane,
                    "original_pane_id": binding.original_pane,
                    "window_id": null,
                    "kind": "primary",
                    "harness": "codex",
                    "harness_version": "best-effort",
                    "display_name": registration.display_name,
                    "objective": null,
                    "generation": binding.generation,
                    "external_session_id": registration.session_id,
                    "status": binding.state.last_state.as_deref().unwrap_or("available"),
                    "status_source": "external-reported",
                    "telemetry_health": "paired",
                    "usage_coverage": coverage,
                    "presence_source": "server-paired-telemetry-lease",
                    "controls": [],
                    "native": false,
                    "source_scope": "server",
                    "paired_original_server": binding.original_server,
                    "paired_current_server": current_server,
                    "rehomed": rehomed,
                    "pairing_state": if rehomed { "rehomed" } else { "paired-original" },
                    "pairing_generation": binding.pairing_generation,
                }))
            })
            .collect()
    }

    pub(super) fn server_paired_cleanup_needed(&self) -> bool {
        !self.control.server_paired().bindings.is_empty()
    }

    pub(super) fn retire_all_server_paired_sources(&mut self) {
        let owners = self
            .control
            .server_paired()
            .bindings
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for owner in owners {
            self.retire_server_paired_source(&owner);
        }
        self.control.server_paired_mut().bindings.clear();
    }

    pub(super) fn codex_paired_observe(
        &mut self,
        request: &JsonRpcRequest,
        connection: &ControlConnectionState,
    ) -> Result<String> {
        self.require_live()?;
        if connection.initialized() {
            return Err(MezError::forbidden(
                "paired Codex hook requires uninitialized Unix ingress",
            ));
        }
        crate::control::validate_control_method_params_schema(request)?;
        let raw = request.params.as_deref().unwrap_or("{}");
        if raw.len() > 4096 {
            return Err(MezError::invalid_args("paired Codex params exceed limit"));
        }
        let params = crate::protocol::strict_json::decode(raw.as_bytes())
            .map_err(|_| MezError::invalid_args("paired Codex params require unique fields"))?;
        let token = text(&params, "launch_token", 64)?;
        let (uid, receipt) = verify_receipt(self, connection, &token)?;
        let pairing_generation = params
            .get("pairing_generation")
            .and_then(serde_json::Value::as_u64)
            .filter(|value| *value > 0 && *value <= 9_007_199_254_740_991)
            .ok_or_else(|| MezError::invalid_args("pairing generation unavailable"))?;
        let claimed_server = text(&params, "server_instance", 512)?;
        let server_instance = current_server_instance(self);
        if claimed_server != server_instance {
            return Err(MezError::forbidden("paired server instance unavailable"));
        }
        let origin = connection
            .unix_origin()
            .filter(|origin| origin.uid() == uid && origin.writer_confirmed())
            .ok_or_else(|| MezError::forbidden("paired hook writer unavailable"))?
            .clone();
        let daemon = verify_codex_daemon(&origin)?;
        let session = text(&params, "external_session_id", 128)?;
        let event = text(&params, "event", 32)?;
        if !matches!(
            event.as_str(),
            "SessionStart"
                | "UserPromptSubmit"
                | "Stop"
                | "PermissionRequest"
                | "PreToolUse"
                | "PostToolUse"
                | "Interrupt"
                | "SessionEnd"
                | "SubagentStart"
                | "SubagentStop"
                | "PreModelRequest"
                | "PostModelRequest"
        ) {
            return Err(MezError::invalid_args("Codex event unavailable"));
        }
        let child = parse_optional_identifier(&params, "agent_id", 128)?;
        if matches!(event.as_str(), "SubagentStart" | "SubagentStop") && child.is_none()
            || child.is_some()
                && !matches!(
                    event.as_str(),
                    "SubagentStart" | "SubagentStop" | "PreModelRequest" | "PostModelRequest"
                )
        {
            return Err(MezError::invalid_args("Codex child event unavailable"));
        }
        let turn = if matches!(event.as_str(), "SessionStart" | "SessionEnd") {
            None
        } else {
            Some(text(&params, "turn_id", 128)?)
        };
        if let Some(turn) = &turn
            && !turn
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:-@".contains(&byte))
        {
            return Err(MezError::invalid_args("Codex turn selector unavailable"));
        }
        let counters = parse_counters(&params)?;
        if counters.is_some() && event != "PostModelRequest" {
            return Err(MezError::invalid_args(
                "Codex counters require a model post",
            ));
        }

        let (root, owner, store) = source_owner(self, uid, &receipt, &daemon)?;
        let (state_path, mut state) = load_source_state(&root, &owner)?;
        let now = current_unix_seconds();
        let exists = self.control.server_paired().bindings.contains_key(&owner);
        if !exists && self.control.server_paired().bindings.len() >= MAX_PAIRED_SOURCES {
            return Err(MezError::new(
                crate::error::MezErrorKind::RateLimited,
                "paired Codex source capacity unavailable",
            ));
        }
        if let Some(binding) = self.control.server_paired().bindings.get(&owner)
            && (binding.uid != uid
                || !harness_pairing::same_root(&binding.root.to_string_lossy(), &root)
                || binding.daemon != daemon
                || (binding.pairing_generation > 0
                    && pairing_generation < binding.pairing_generation))
        {
            return Err(MezError::forbidden("paired Codex source changed"));
        }
        let generation = self.control.server_paired().next_generation(&owner);
        if !self.control.server_paired().bindings.contains_key(&owner) {
            self.control.server_paired_mut().bindings.insert(
                owner.clone(),
                PairedBinding {
                    uid,
                    owner: owner.clone(),
                    root: root.clone(),
                    original_server: receipt.original_server.clone(),
                    original_pane: receipt.pane.clone(),
                    daemon,
                    session_id: session.clone(),
                    generation,
                    pairing_generation,
                    expires_at_unix_seconds: now.saturating_add(LEASE_SECONDS),
                    retired: false,
                    registration: None,
                    state: state.clone(),
                },
            );
        }
        if state.ended && !matches!(event.as_str(), "SessionEnd" | "SessionStart") {
            return Err(MezError::forbidden("paired Codex source retired"));
        }
        if !matches!(event.as_str(), "SessionStart" | "SessionEnd")
            && state.current_session.as_deref() != Some(session.as_str())
        {
            return Err(MezError::conflict("paired Codex session unavailable"));
        }
        let mut response = match event.as_str() {
            "SessionStart" => {
                let boundary = text(&params, "session_boundary", 32)?;
                if !matches!(boundary.as_str(), "startup" | "resume" | "clear" | "fork") {
                    return Err(MezError::invalid_args("Codex session boundary unavailable"));
                }
                let reset_session =
                    state.ended || state.current_session.as_deref() != Some(session.as_str());
                if reset_session {
                    self.retire_server_paired_registration(&owner);
                    state.ended = false;
                    state.started = false;
                    state.current_session = Some(session.clone());
                    state.turns_seen.clear();
                    state.children.clear();
                    state.model_custody.clear();
                    state.poisoned.clear();
                    state.current_turn = None;
                    state.turn_state = None;
                }
                state.ended = false;
                if reset_session || !state.started {
                    state.started = true;
                    state.presentation_seq = state
                        .presentation_seq
                        .checked_add(1)
                        .ok_or_else(|| MezError::invalid_state("paired sequence exhausted"))?;
                    state.last_state = Some("ready".into());
                }
                if let Some(binding) = self.paired_binding_mut(&owner) {
                    binding.session_id = session.clone();
                }
                let agent_id = self.ensure_registration_for(&owner)?;
                let binding = self
                    .paired_binding_mut(&owner)
                    .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                binding.state = state.clone();
                binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                binding.pairing_generation = pairing_generation;
                harness_pairing::write_source_state(&state_path, &state)?;
                serde_json::json!({
                    "protocol": "external-agent/1",
                    "registered": true,
                    "accepted": true,
                    "controls": [],
                    "paired": true,
                    "agent_id": agent_id.as_str(),
                    "generation": binding.generation,
                    "external_session_id": session,
                    "usage": if state.reports_seen { "request-bound-external-reported" } else { "unavailable-source-continuity" },
                    "observer_transport": "paired-server",
                    "expires_at_unix_seconds": binding.expires_at_unix_seconds,
                    "lease_seconds": LEASE_SECONDS,
                    "observer_epoch": 1,
                    "observer_instance": "codex-paired-server-1",
                    "observer_witness": harness_pairing::digest(&["codex-paired-witness/1", &owner, &server_instance]),
                    "original_server": binding.original_server,
                    "current_server": server_instance,
                    "rehomed": binding.original_server != server_instance,
                })
            }
            "SessionEnd" => {
                if state.ended || state.current_session.as_deref() != Some(session.as_str()) {
                    serde_json::json!({"retired": true, "changed": false, "sequence": state.presentation_seq})
                } else {
                    state.ended = true;
                    state.started = false;
                    state.presentation_seq = state
                        .presentation_seq
                        .checked_add(1)
                        .ok_or_else(|| MezError::invalid_state("paired sequence exhausted"))?;
                    state.last_state = Some("complete".into());
                    harness_pairing::write_source_state(&state_path, &state)?;
                    let binding = self
                        .paired_binding_mut(&owner)
                        .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                    binding.state = state.clone();
                    binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                    self.retire_server_paired_registration(&owner);
                    serde_json::json!({"retired": true, "changed": true, "sequence": state.presentation_seq})
                }
            }
            "SubagentStart" | "SubagentStop" => {
                let child_id = child
                    .as_ref()
                    .ok_or_else(|| MezError::invalid_args("Codex child event unavailable"))?;
                let child_turn = turn
                    .clone()
                    .ok_or_else(|| MezError::invalid_args("Codex child turn unavailable"))?;
                let changed = if event == "SubagentStart" {
                    if let Some(existing) = state.children.get(child_id) {
                        if existing.initial_turn != child_turn {
                            return Err(MezError::conflict(
                                "Codex original child cannot be replaced",
                            ));
                        }
                        false
                    } else {
                        let aggregate = state
                            .children
                            .values()
                            .map(|child| child.seen_turns.len())
                            .sum::<usize>();
                        if state.children.len() >= 128 || aggregate >= MAX_TURNS {
                            return Err(MezError::forbidden(
                                "Codex child fence capacity unavailable",
                            ));
                        }
                        state.children.insert(
                            child_id.clone(),
                            PairedChild {
                                initial_turn: child_turn.clone(),
                                current_turn: child_turn.clone(),
                                seen_turns: BTreeSet::from([child_turn]),
                                last_stop: None,
                            },
                        );
                        true
                    }
                } else {
                    let entry = state.children.get_mut(child_id).ok_or_else(|| {
                        MezError::forbidden("Codex original child start unavailable")
                    })?;
                    let changed = entry.last_stop.as_deref() != Some(child_turn.as_str());
                    entry.last_stop = Some(child_turn);
                    changed
                };
                let binding = self
                    .paired_binding_mut(&owner)
                    .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                binding.state = state.clone();
                binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                binding.pairing_generation = pairing_generation;
                harness_pairing::write_source_state(&state_path, &state)?;
                serde_json::json!({"observed": true, "changed": changed})
            }
            "PreModelRequest" => {
                let turn = turn.ok_or_else(|| MezError::invalid_args("Codex turn unavailable"))?;
                let turn_key = if let Some(child_id) = &child {
                    let aggregate = state
                        .children
                        .values()
                        .map(|child| child.seen_turns.len())
                        .sum::<usize>();
                    let child = state.children.get_mut(child_id).ok_or_else(|| {
                        MezError::forbidden("Codex original child start unavailable")
                    })?;
                    if child.current_turn != turn
                        && (child.seen_turns.contains(&turn) || child.seen_turns.len() >= MAX_TURNS)
                    {
                        return Err(MezError::conflict("Codex child turn has retired"));
                    }
                    if !child.seen_turns.contains(&turn) && aggregate >= MAX_TURNS {
                        return Err(MezError::forbidden(
                            "Codex child fence capacity unavailable",
                        ));
                    }
                    child.seen_turns.insert(turn.clone());
                    child.current_turn = turn.clone();
                    harness_pairing::digest(&["paired-child-turn/1", child_id, &turn])
                } else {
                    if state.current_turn.as_deref() != Some(turn.as_str()) {
                        return Err(MezError::conflict("Codex current turn unavailable"));
                    }
                    turn.clone()
                };
                let writer_pid = origin.identity.process_id;
                let writer_start = origin.identity.start_token;
                let marker = request_marker(
                    &owner,
                    &session,
                    &turn_key,
                    &daemon,
                    writer_pid,
                    writer_start,
                );
                if state.poisoned.contains(&turn_key) {
                    report_gap(
                        &mut state,
                        &state_path,
                        "unavailable-codex-usage-request-readiness",
                    )?;
                    let binding = self
                        .paired_binding_mut(&owner)
                        .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                    binding.state = state;
                    binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                    binding.pairing_generation = pairing_generation;
                    return Ok(serde_json::json!({
                        "observed": true,
                        "accepted": false,
                        "durable": false,
                        "reason": "unavailable-codex-usage-request-readiness",
                    })
                    .to_string());
                }
                let fresh_custody = if let Some(existing) = state.model_custody.get(&turn_key) {
                    if existing.marker != marker
                        || existing.writer_pid != writer_pid
                        || existing.writer_start_token != writer_start
                    {
                        state.poisoned.insert(turn_key.clone());
                        report_gap(
                            &mut state,
                            &state_path,
                            "unavailable-codex-usage-request-readiness",
                        )?;
                        let binding = self
                            .paired_binding_mut(&owner)
                            .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                        binding.state = state;
                        binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                        binding.pairing_generation = pairing_generation;
                        return Ok(serde_json::json!({
                            "observed": true,
                            "accepted": false,
                            "durable": false,
                            "reason": "unavailable-codex-usage-request-readiness",
                        })
                        .to_string());
                    }
                    false
                } else {
                    if state.model_custody.len() + state.poisoned.len() >= MAX_TURNS {
                        return Err(MezError::forbidden(
                            "Codex request fence capacity unavailable",
                        ));
                    }
                    true
                };
                origin.reobserve().map_err(|_| {
                    MezError::forbidden("paired Codex helper changed before request admission")
                })?;
                let helper_pid = origin.identity.process_id;
                let cwd_before = mez_mux::process::current_working_directory_for_pid(helper_pid)
                    .and_then(|cwd| std::fs::canonicalize(cwd).ok());
                let project = project_origin_for_hook(self, helper_pid);
                let _ = store.begin_external_request(
                    &owner,
                    "codex",
                    &marker,
                    project.project_id(),
                    now,
                )?;
                origin.reobserve().map_err(|_| {
                    MezError::forbidden("paired Codex helper changed during request admission")
                })?;
                let cwd_after = mez_mux::process::current_working_directory_for_pid(helper_pid)
                    .and_then(|cwd| std::fs::canonicalize(cwd).ok());
                if cwd_before != cwd_after {
                    return Err(MezError::forbidden("paired Codex hook origin changed"));
                }
                if fresh_custody {
                    state.model_custody.insert(
                        turn_key,
                        PairedCustody {
                            marker,
                            writer_pid,
                            writer_start_token: writer_start,
                        },
                    );
                }
                let binding = self
                    .paired_binding_mut(&owner)
                    .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                binding.state = state.clone();
                binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                binding.pairing_generation = pairing_generation;
                harness_pairing::write_source_state(&state_path, &state)?;
                serde_json::json!({
                    "observed": true,
                    "accepted": true,
                    "durable": true,
                    "applied": true,
                    "revision": 1,
                    "paired": true,
                    "coverage": {"source": "external-reported", "reasoning_known": true},
                })
            }
            "PostModelRequest" => {
                let turn = turn.ok_or_else(|| MezError::invalid_args("Codex turn unavailable"))?;
                let turn_key = if let Some(child_id) = &child {
                    if !state.children.contains_key(child_id) {
                        return Err(MezError::forbidden(
                            "Codex original child start unavailable",
                        ));
                    }
                    harness_pairing::digest(&["paired-child-turn/1", child_id, &turn])
                } else {
                    turn.clone()
                };
                let marker = match state.model_custody.get(&turn_key) {
                    Some(custody) if !state.poisoned.contains(&turn_key) => custody.marker.clone(),
                    _ => {
                        report_gap(
                            &mut state,
                            &state_path,
                            "unavailable-codex-usage-request-readiness",
                        )?;
                        let binding = self
                            .paired_binding_mut(&owner)
                            .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                        binding.state = state;
                        binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                        return Ok(serde_json::json!({
                            "observed": true,
                            "accepted": false,
                            "durable": false,
                            "reason": "unavailable-codex-usage-request-readiness",
                        })
                        .to_string());
                    }
                };
                let Some(counters) = counters else {
                    report_gap(
                        &mut state,
                        &state_path,
                        "unavailable-codex-usage-finalized-counters",
                    )?;
                    let binding = self
                        .paired_binding_mut(&owner)
                        .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                    binding.state = state;
                    binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                    return Ok(serde_json::json!({
                        "observed": true,
                        "accepted": false,
                        "durable": false,
                        "reason": "unavailable-codex-usage-finalized-counters",
                    })
                    .to_string());
                };
                let event_id = harness_pairing::digest(&["codex-paired-model-outcome/1", &marker]);
                let mut report = ExternalUsageReport {
                    owner: owner.clone(),
                    project: None,
                    harness: "codex".into(),
                    epoch: "request-observation".into(),
                    event_id,
                    sequence: 1,
                    mode: "observation".into(),
                    baseline: false,
                    observed_at: now,
                    completion_ms: None,
                    model: ModelTokenUsageKey::new("unavailable", "unavailable"),
                    counters,
                };
                report.epoch = crate::storage::token_usage::external_observation_epoch(&report)?;
                let frozen = match store.freeze_external_request_report(&report, &marker) {
                    Ok(frozen) => frozen,
                    Err(error) if error.kind() == MezErrorKind::Forbidden => {
                        report_gap(
                            &mut state,
                            &state_path,
                            "unavailable-codex-usage-request-readiness",
                        )?;
                        let binding = self
                            .paired_binding_mut(&owner)
                            .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                        binding.state = state;
                        binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                        return Ok(serde_json::json!({
                            "observed": true,
                            "accepted": false,
                            "durable": false,
                            "reason": "unavailable-codex-usage-request-readiness",
                        })
                        .to_string());
                    }
                    Err(error) => return Err(error),
                };
                let commit = store.ingest_external_request(&frozen, now)?;
                state.reports_seen = true;
                origin.reobserve().map_err(|_| {
                    MezError::forbidden("Codex paired helper changed during report settlement")
                })?;
                let binding = self
                    .paired_binding_mut(&owner)
                    .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                binding.state = state.clone();
                binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                binding.pairing_generation = pairing_generation;
                harness_pairing::write_source_state(&state_path, &state)?;
                serde_json::json!({
                    "accepted": true,
                    "durable": true,
                    "applied": commit.applied,
                    "revision": commit.revision,
                    "paired": true,
                    "coverage": {
                        "reasoning_known": commit.totals.reasoning_tokens.is_some(),
                        "source": "external-reported",
                    },
                })
            }
            lifecycle => {
                let turn = turn.ok_or_else(|| MezError::invalid_args("Codex turn unavailable"))?;
                let next_state = match lifecycle {
                    "UserPromptSubmit" => "running",
                    "Stop" => "ready",
                    "PermissionRequest" => "approval-wait",
                    "PreToolUse" | "PostToolUse" => "running",
                    "Interrupt" => "interrupted",
                    _ => return Err(MezError::invalid_args("Codex event unavailable")),
                };
                let mut changed = false;
                if lifecycle == "UserPromptSubmit" {
                    if state.current_turn.as_deref() == Some(&turn) {
                        changed = false;
                    } else {
                        if state.turns_seen.contains(&turn) || state.turns_seen.len() >= MAX_TURNS {
                            return Err(MezError::conflict("Codex turn has retired"));
                        }
                        state.turns_seen.insert(turn.clone());
                        state.current_turn = Some(turn.clone());
                        state.turn_state = Some(next_state.into());
                        changed = true;
                    }
                } else if state.current_turn.as_deref() != Some(&turn) {
                    return Err(MezError::conflict("Codex current turn unavailable"));
                } else if state.turn_state.as_deref() != Some(next_state) {
                    state.turn_state = Some(next_state.into());
                    changed = true;
                }
                if changed {
                    let sequence = update_binding_presentation(
                        self.paired_binding_mut(&owner)
                            .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?,
                        next_state,
                    )?;
                    self.ensure_registration_for(&owner)?;
                    let binding = self
                        .paired_binding_mut(&owner)
                        .ok_or_else(|| MezError::invalid_state("paired binding unavailable"))?;
                    state.presentation_seq = sequence;
                    state.last_state = Some(next_state.into());
                    binding.state = state.clone();
                    binding.expires_at_unix_seconds = now.saturating_add(LEASE_SECONDS);
                    binding.pairing_generation = pairing_generation;
                    harness_pairing::write_source_state(&state_path, &state)?;
                }
                serde_json::json!({"observed": true, "changed": changed, "sequence": state.presentation_seq})
            }
        };
        if let Some(object) = response.as_object_mut() {
            object.insert("server_instance".into(), server_instance.into());
            object.insert("original_server".into(), receipt.original_server.into());
        }
        Ok(response.to_string())
    }
}
