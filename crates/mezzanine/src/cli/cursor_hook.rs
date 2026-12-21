//! Native Cursor interactive command-hook projection, never IDE schema attestation.
//!
//! CLI changelog and vendor support confirm conversation/generation correlation
//! for interactive hooks. Session labels are only selectors; the daemon proves
//! native writer/direct creator/root. Non-interactive generation fallbacks,
//! children, content and unknown counters never become lifecycle/usage authority.
//! Strict64KiB/250ms input and one bounded local exchange remain neutral on loss.

use super::{Args, MezError, Result, SocketSelection, Write};
use crate::config::ConfigPaths;
use crate::integrations::cursor_topology;
use crate::integrations::harness_pairing::{self, PairedSelection, PairingRoute};
use crate::runtime::{RuntimeEnv, default_socket_directory};
use mez_mux::process::ProcessParentIdentity;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Fixed non-permission topics; no general control selector can enter argv.
const EVENTS: &[&str] = &[
    "sessionStart",
    "beforeSubmitPrompt",
    "postToolUse",
    "preCompact",
    "afterAgentResponse",
    "stop",
    "sessionEnd",
];

/// Code-owned event argv cannot supply source, session or native authority.
#[derive(Debug, Clone, Args)]
pub(super) struct CursorHookArgs {
    /// Supported native topic, not a vendor decision or caller-selected RPC.
    #[arg(value_parser = ["sessionStart", "beforeSubmitPrompt", "postToolUse", "preCompact", "afterAgentResponse", "stop", "sessionEnd"])]
    pub(super) event: String,
}

/// Fixed exact argv runs before HOME/config/CPU startup, without vendor launch.
pub(crate) fn run_internal_process(arguments: &[std::ffi::OsString]) -> Option<u8> {
    if arguments.len() == 2 && arguments[1] == "cursor-pairing-worker" {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return Some(1);
        };
        return Some(u8::from(runtime.block_on(run_pairing_worker()).is_err()));
    }
    if arguments.len() != 3
        || arguments[1] != "cursor-hook"
        || !arguments[2]
            .to_str()
            .is_some_and(|event| EVENTS.contains(&event))
    {
        return None;
    }
    let event = arguments[2].to_str()?;
    let mut stdout = std::io::stdout();
    if let Some(daemon) = persistent_daemon() {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            let _ = read_input_from(&std::io::stdin());
            return Some(u8::from(writeln!(stdout, "{{}}").is_err()));
        };
        let association = std::env::var_os(harness_pairing::ENV_VAR);
        let result = match persistent_route(association.as_deref(), &daemon) {
            Ok(route) => runtime.block_on(run_paired(event, &route, daemon, &mut stdout)),
            Err(_) => {
                let _ = read_input_from(&std::io::stdin());
                writeln!(stdout, "{{}}").map_err(Into::into)
            }
        };
        return Some(u8::from(result.is_err()));
    }
    let discovery = std::env::var_os("MEZ");
    if let Ok(Some(socket)) = super::env::socket_selection_from_mez(discovery.as_ref())
        && let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    {
        let pane = std::env::var("MEZ_PANE").ok();
        return Some(u8::from(
            runtime
                .block_on(run(event, &socket, pane.as_deref(), &mut stdout))
                .is_err(),
        ));
    }
    let _ = read_input_from(&std::io::stdin());
    Some(u8::from(writeln!(stdout, "{{}}").is_err()))
}

/// Zeroized temporary content under a strict byte/deadline limit; full-cap input
/// is unavailable without an extra EOF read. No payload file or transcript opens.
fn read_input_from(input: &impl std::os::fd::AsFd) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    let deadline = Instant::now() + Duration::from_millis(250);
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    let mut buffer = zeroize::Zeroizing::new([0u8; 4096]);
    while bytes.len() < 65_536 {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| MezError::invalid_state("Cursor input unavailable"))?;
        let timeout = rustix::event::Timespec::try_from(remaining)
            .map_err(|_| MezError::invalid_state("Cursor input unavailable"))?;
        let mut fds = [rustix::event::PollFd::new(
            input,
            rustix::event::PollFlags::IN,
        )];
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Err(MezError::invalid_state("Cursor input unavailable")),
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(std::io::Error::from(error).into()),
            Ok(_) => {}
        }
        let length = buffer.len().min(65_536 - bytes.len());
        let count = match rustix::io::read(input, &mut buffer[..length]) {
            Err(rustix::io::Errno::INTR) => continue,
            result => result.map_err(std::io::Error::from)?,
        };
        if count == 0 {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    Err(MezError::invalid_args("Cursor input unavailable"))
}

/// Only bounded inert IDs survive projection; errors never include vendor text.
fn identifier(value: &serde_json::Value, key: &str) -> Result<String> {
    value[key]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
        })
        .map(str::to_owned)
        .ok_or_else(|| MezError::invalid_args("Cursor identity unavailable"))
}

struct CursorFields {
    session: String,
    generation: Option<String>,
    status: Option<String>,
    loop_count: Option<u64>,
    is_background_agent: Option<bool>,
    composer_mode: Option<String>,
}

/// Parses the exact documented CLI fields shared by direct and paired paths.
fn parse_fields(event: &str, bytes: &[u8]) -> Result<Option<CursorFields>> {
    if bytes.len() >= 65_536 || !EVENTS.contains(&event) {
        return Err(MezError::invalid_args("Cursor observation unavailable"));
    }
    let value = crate::protocol::strict_json::decode(bytes)
        .map_err(|_| MezError::invalid_args("Cursor observation unavailable"))?;
    if value["hook_event_name"] != event {
        return Err(MezError::invalid_args("Cursor event unavailable"));
    }
    if [
        "subagent_id",
        "parent_conversation_id",
        "agent_id",
        "subagent_type",
    ]
    .iter()
    .any(|key| value.get(key).is_some())
    {
        return Ok(None);
    }
    let session = identifier(&value, "conversation_id")?;
    if event == "sessionStart" {
        if identifier(&value, "session_id")? != session {
            return Err(MezError::invalid_args(
                "Cursor session association unavailable",
            ));
        }
        let is_background_agent = value
            .get("is_background_agent")
            .and_then(serde_json::Value::as_bool);
        let composer_mode = value
            .get("composer_mode")
            .and_then(serde_json::Value::as_str)
            .filter(|mode| {
                !mode.is_empty()
                    && mode.len() <= 32
                    && mode
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            })
            .map(str::to_owned);
        return Ok(Some(CursorFields {
            session,
            generation: None,
            status: None,
            loop_count: None,
            is_background_agent,
            composer_mode,
        }));
    }
    if event == "sessionEnd" {
        if identifier(&value, "session_id")? != session
            || !value["reason"].as_str().is_some_and(|reason| {
                matches!(
                    reason,
                    "completed" | "aborted" | "error" | "window_close" | "user_close"
                )
            })
        {
            return Ok(None);
        }
        return Ok(Some(CursorFields {
            session,
            generation: None,
            status: None,
            loop_count: None,
            is_background_agent: None,
            composer_mode: None,
        }));
    }
    let generation = identifier(&value, "generation_id")?;
    if generation == session {
        return Ok(None);
    }
    if event == "stop" {
        let status = value["status"]
            .as_str()
            .filter(|status| matches!(*status, "completed" | "aborted" | "error"))
            .ok_or_else(|| MezError::invalid_args("Cursor stop unavailable"))?
            .to_owned();
        let Some(loop_count) = value["loop_count"]
            .as_u64()
            .filter(|count| *count <= 9_007_199_254_740_991)
        else {
            return Ok(None);
        };
        return Ok(Some(CursorFields {
            session,
            generation: Some(generation),
            status: Some(status),
            loop_count: Some(loop_count),
            is_background_agent: None,
            composer_mode: None,
        }));
    }
    Ok(Some(CursorFields {
        session,
        generation: Some(generation),
        status: None,
        loop_count: None,
        is_background_agent: None,
        composer_mode: None,
    }))
}

/// Builds the paired observation without fabricating a pane or session identity.
fn paired_observation(event: &str, bytes: &[u8]) -> Result<Option<serde_json::Value>> {
    let Some(fields) = parse_fields(event, bytes)? else {
        return Ok(None);
    };
    let value = if event == "sessionStart" {
        let mut params =
            serde_json::json!({"external_session_id":fields.session,"event":"sessionStart"});
        if let Some(background) = fields.is_background_agent {
            params["is_background_agent"] = background.into();
        }
        if let Some(mode) = fields.composer_mode {
            params["composer_mode"] = mode.into();
        }
        params
    } else if event == "sessionEnd" {
        serde_json::json!({"external_session_id":fields.session,"event":"sessionEnd"})
    } else {
        let mut params = serde_json::json!({
            "external_session_id":fields.session,
            "event":event,
            "generation_id":fields.generation,
        });
        if event == "stop" {
            params["status"] = fields.status.into();
            params["loop_count"] = fields.loop_count.into();
        }
        params
    };
    Ok(Some(value))
}

/// Builds exact native declaration/observation metadata, not counters or context.
/// Common fields are corroborated for CLI by vendor support, not assumed from IDE.
fn request(event: &str, bytes: &[u8], pane: &str) -> Result<Option<String>> {
    if pane.len() < 2
        || pane.len() > 64
        || !pane.starts_with('%')
        || !pane[1..].bytes().all(|b| b.is_ascii_digit())
    {
        return Err(MezError::invalid_args("Cursor observation unavailable"));
    }
    let Some(fields) = parse_fields(event, bytes)? else {
        return Ok(None);
    };
    let session = fields.session;
    let (method, params) = if event == "sessionStart" {
        (
            "agent/external/curated-enroll",
            serde_json::json!({"pane_id":pane,"harness":"cursor","version":"best-effort","display_name":"Cursor","external_session_id":session,"observer_kind":"command-hook","observer_instance":"cursor-local-hooks-1","source_contract":"cursor-local-command/1","session_boundary":"session-start"}),
        )
    } else if event == "sessionEnd" {
        (
            "agent/external/cursor-observe",
            serde_json::json!({"pane_id":pane,"external_session_id":session,"event":event}),
        )
    } else {
        let mut params =
            serde_json::json!({"pane_id":pane,"external_session_id":session,"event":event});
        params["generation_id"] = fields.generation.into();
        if event == "stop" {
            params["status"] = fields.status.into();
        }
        ("agent/external/cursor-observe", params)
    };
    let body =
        serde_json::json!({"jsonrpc":"2.0","id":"cursor-hook","method":method,"params":params})
            .to_string();
    crate::control::validate_control_method_params_schema(
        &crate::control::parse_json_rpc_request(&body)?,
    )?;
    Ok(Some(body))
}

/// At most one same-user bounded exchange; only required output write may fail.
pub(super) async fn run<W: Write>(
    event: &str,
    socket: &SocketSelection,
    pane: Option<&str>,
    stdout: &mut W,
) -> Result<()> {
    if let Ok(bytes) = read_input_from(&std::io::stdin())
        && let Some(pane) = pane
        && let Ok(Some(body)) = request(event, &bytes, pane)
    {
        let _ = super::harness_event::exchange_result(
            super::selected_socket_path(socket),
            &body,
            "cursor-hook",
        )
        .await;
    }
    writeln!(stdout, "{{}}")?;
    Ok(())
}

fn persistent_daemon() -> Option<ProcessParentIdentity> {
    let self_pid = std::process::id();
    let helper = mez_mux::process::process_parent_identity_for_pid(self_pid)?;
    let daemon_pid = helper.parent_process_id;
    if daemon_pid == 0 {
        return None;
    }
    let daemon = mez_mux::process::process_parent_identity_for_pid(daemon_pid)?;
    if cursor_topology::observed(daemon_pid).is_none()
        || daemon.process_id != daemon_pid
        || helper.parent_process_id != daemon_pid
        || mez_mux::process::process_parent_identity_for_pid(self_pid) != Some(helper)
        || mez_mux::process::process_parent_identity_for_pid(daemon_pid) != Some(daemon)
    {
        return None;
    }
    Some(daemon)
}

fn worker_daemon() -> Option<ProcessParentIdentity> {
    persistent_daemon()
}

/// Only genuine absence selects the fallback. Empty, non-UTF-8, or otherwise
/// invalid inherited evidence is not a preexisting daemon's launch context.
fn persistent_route(
    association: Option<&std::ffi::OsStr>,
    daemon: &ProcessParentIdentity,
) -> Result<PairingRoute> {
    let mut route = match association {
        Some(raw) => {
            let text = raw
                .to_str()
                .ok_or_else(|| MezError::invalid_args("launch association unavailable"))?;
            PairingRoute::from_envelope(&harness_pairing::parse_envelope(text)?)
        }
        None => no_original_route(daemon)?,
    };
    route.require_native_server = true;
    Ok(route)
}

fn no_original_route(daemon: &ProcessParentIdentity) -> Result<PairingRoute> {
    let paths = ConfigPaths::from_process_env()?;
    let runtime = default_socket_directory(&RuntimeEnv::from_process())?;
    Ok(PairingRoute::no_original(
        paths.root().to_path_buf(),
        runtime.path,
        daemon,
    ))
}

fn record_diagnostic(root: &Path, uid: u32, daemon: &ProcessParentIdentity, code: &str) {
    let _ =
        harness_pairing::write_diagnostic(root, uid, daemon.process_id, daemon.start_token, code);
}

/// Returns whether delivery should run, even if this callback could not enter
/// a full queue. An expired worker must not strand the accepted observations.
fn spool_payload_and_check_delivery(
    root: &Path,
    uid: u32,
    daemon: &ProcessParentIdentity,
    value: &serde_json::Value,
) -> bool {
    use harness_pairing::SpoolAppendError;
    let (code, should_drain) = match harness_pairing::write_spool_payload(
        root,
        uid,
        daemon.process_id,
        daemon.start_token,
        value,
    ) {
        Ok(_) => return true,
        Err(SpoolAppendError::Full) => ("spool-overflow", true),
        Err(SpoolAppendError::Busy) => ("spool-writer-busy", false),
        Err(SpoolAppendError::Unavailable) => ("spool-write-unavailable", false),
    };
    record_diagnostic(root, uid, daemon, code);
    should_drain
}

fn paired_body(
    route: &PairingRoute,
    pairing_generation: u64,
    server_instance: &str,
    observation: &serde_json::Value,
) -> Result<String> {
    let mut params = observation.clone();
    let object = params
        .as_object_mut()
        .ok_or_else(|| MezError::invalid_state("Cursor paired observation unavailable"))?;
    if route.is_no_original() {
        object.insert("no_original".into(), true.into());
    } else {
        object.insert("launch_token".into(), route.token.clone().into());
    }
    object.insert("pairing_generation".into(), pairing_generation.into());
    object.insert("server_instance".into(), server_instance.to_string().into());
    let body = serde_json::json!({
        "jsonrpc":"2.0",
        "id":"cursor-hook",
        "method":"agent/external/cursor-paired",
        "params":params,
    })
    .to_string();
    crate::control::validate_control_method_params_schema(
        &crate::control::parse_json_rpc_request(&body)?,
    )?;
    Ok(body)
}

fn paired_delivery_complete(
    event: &str,
    route: &PairingRoute,
    generation: u64,
    server: &str,
    observation: &serde_json::Value,
    reply: &serde_json::Value,
) -> bool {
    if reply["server_instance"] != server
        || reply["pairing_generation"].as_u64() != Some(generation)
        || reply["external_session_id"] != observation["external_session_id"]
        || reply["event"] != event
        || reply["generation_id"] != observation["generation_id"]
        || reply["no_original"].as_bool() != Some(route.is_no_original())
        || reply["original_server"] != route.original_server.as_deref().unwrap_or("no-original")
    {
        return false;
    }
    match event {
        "sessionStart" => {
            reply["protocol"] == "external-agent/1"
                && reply["paired"] == true
                && (reply["registered"] == true
                    || (reply["registered"] == false && reply["observed"] == true))
        }
        "sessionEnd" => reply["retired"] == true,
        _ => reply["observed"] == true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PairedDelivery {
    Complete,
    Rejected,
    Unavailable,
}

async fn deliver_paired(
    socket: &Path,
    route: &PairingRoute,
    pairing_generation: u64,
    server_instance: &str,
    observation: &serde_json::Value,
) -> PairedDelivery {
    let Some(event) = observation.get("event").and_then(serde_json::Value::as_str) else {
        return PairedDelivery::Rejected;
    };
    let Ok(body) = paired_body(route, pairing_generation, server_instance, observation) else {
        return PairedDelivery::Rejected;
    };
    match super::harness_event::exchange_paired_event_result(
        socket,
        &body,
        "cursor-hook",
        server_instance,
    )
    .await
    {
        Ok(super::harness_event::EventExchangeResult::Observed(reply)) => {
            if paired_delivery_complete(
                event,
                route,
                pairing_generation,
                server_instance,
                observation,
                &reply,
            ) {
                PairedDelivery::Complete
            } else {
                PairedDelivery::Unavailable
            }
        }
        Ok(super::harness_event::EventExchangeResult::Rejected) => PairedDelivery::Rejected,
        Err(_) => PairedDelivery::Unavailable,
    }
}

fn spawn_worker(route: &PairingRoute, daemon: &ProcessParentIdentity) {
    harness_pairing::spawn_pairing_worker(
        &route.root,
        crate::runtime::current_effective_uid(),
        daemon,
        c"cursor-pairing-worker",
    );
}

async fn flush_spool(
    route: &PairingRoute,
    daemon: &ProcessParentIdentity,
    pairing_generation: u64,
    server_instance: &str,
    socket: &Path,
) -> bool {
    let uid = crate::runtime::current_effective_uid();
    let Ok(entries) = harness_pairing::read_spool_payloads(
        &route.root,
        uid,
        daemon.process_id,
        daemon.start_token,
    ) else {
        return false;
    };
    for (path, observation) in entries {
        match deliver_paired(
            socket,
            route,
            pairing_generation,
            server_instance,
            &observation,
        )
        .await
        {
            result @ (PairedDelivery::Complete | PairedDelivery::Rejected) => {
                if result == PairedDelivery::Rejected {
                    record_diagnostic(&route.root, uid, daemon, "spool-gap");
                }
                if harness_pairing::remove_spool_payload(&path).is_err() {
                    return false;
                }
            }
            PairedDelivery::Unavailable => return false,
        }
    }
    true
}

fn selection_code(route: &PairingRoute, generation: u64, server_instance: &str) -> &'static str {
    let rehomed = match &route.original_server {
        Some(original) => original != server_instance,
        None => generation > 1,
    };
    if rehomed {
        "rehomed"
    } else if route.is_no_original() {
        "no-original"
    } else {
        "paired-original"
    }
}

async fn run_paired<W: Write>(
    event: &str,
    route: &PairingRoute,
    daemon: ProcessParentIdentity,
    stdout: &mut W,
) -> Result<()> {
    let Ok(bytes) = read_input_from(&std::io::stdin()) else {
        writeln!(stdout, "{{}}")?;
        return Ok(());
    };
    let Ok(Some(observation)) = paired_observation(event, &bytes) else {
        writeln!(stdout, "{{}}")?;
        return Ok(());
    };
    let uid = crate::runtime::current_effective_uid();
    if spool_payload_and_check_delivery(&route.root, uid, &daemon, &observation) {
        // Cursor gives the complete command one second. Input can consume 250 ms;
        // the remaining work can be retried from the same queue, not from stdin.
        let drained =
            tokio::time::timeout(Duration::from_millis(550), drain_paired(route, &daemon)).await;
        if !matches!(drained, Ok(Ok(true))) {
            spawn_worker(route, &daemon);
        }
    }
    writeln!(stdout, "{{}}")?;
    Ok(())
}

/// The hook and its relinker share one delivery owner. Other callbacks may
/// enqueue while it is waiting on a socket, but cannot race route publication.
async fn drain_paired(route: &PairingRoute, daemon: &ProcessParentIdentity) -> Result<bool> {
    let root = &route.root;
    let uid = crate::runtime::current_effective_uid();
    let Some(_delivery) = harness_pairing::try_delivery_lock(root, uid, daemon)? else {
        return Ok(false);
    };
    let state_path =
        harness_pairing::state_file_path(root, uid, daemon.process_id, daemon.start_token);
    let previous = harness_pairing::read_state(&state_path)?;
    let selection = harness_pairing::resolve_pairing_route(route, daemon, previous.as_ref()).await;
    let Some(publication) = harness_pairing::try_route_lock(root, uid, daemon)? else {
        return Ok(false);
    };
    match selection {
        PairedSelection::Target { socket, reply } => {
            let state = harness_pairing::persist_pairing_selection(
                route,
                daemon,
                &state_path,
                previous,
                &reply,
                &socket,
            )?;
            drop(publication);
            record_diagnostic(
                root,
                uid,
                daemon,
                selection_code(route, state.generation, &reply.server_instance),
            );
            return Ok(flush_spool(
                route,
                daemon,
                state.generation,
                &reply.server_instance,
                &socket,
            )
            .await);
        }
        PairedSelection::Transient => {
            record_diagnostic(root, uid, daemon, "waiting-for-server-transient-timeout");
            harness_pairing::persist_pairing_waiting(route, daemon, &state_path, previous);
        }
        PairedSelection::NoServer => {
            record_diagnostic(
                root,
                uid,
                daemon,
                if route.is_no_original() {
                    "waiting-for-server-no-original"
                } else {
                    "waiting-for-server"
                },
            );
            harness_pairing::persist_pairing_waiting(route, daemon, &state_path, previous);
        }
        PairedSelection::Rejected => {
            record_diagnostic(root, uid, daemon, "stale-or-incompatible-pairing");
        }
    }
    Ok(false)
}

struct WorkerLock(PathBuf);

impl Drop for WorkerLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

enum RelinkDaemonState {
    Current,
    Unconfirmed,
    Gone,
}

fn relink_daemon_state(
    root: &Path,
    uid: u32,
    daemon: &ProcessParentIdentity,
    observed: Option<ProcessParentIdentity>,
) -> RelinkDaemonState {
    let pid = daemon.process_id;
    let start = daemon.start_token;
    if observed.is_some_and(|identity| identity.process_id == pid && identity.start_token == start)
    {
        RelinkDaemonState::Current
    } else if harness_pairing::incarnation_is_gone_with_identity(pid, start, observed) {
        let _ = std::fs::remove_dir_all(harness_pairing::spool_directory(root, uid, pid, start));
        RelinkDaemonState::Gone
    } else {
        RelinkDaemonState::Unconfirmed
    }
}

async fn run_pairing_worker() -> Result<()> {
    let daemon =
        worker_daemon().ok_or_else(|| MezError::forbidden("pairing worker daemon unavailable"))?;
    let association = std::env::var_os(harness_pairing::ENV_VAR);
    let route = persistent_route(association.as_deref(), &daemon)?;
    let root = route.root.clone();
    let uid = crate::runtime::current_effective_uid();
    harness_pairing::groom_dead_pairing_records(&root, uid);
    let Some(_relink) = harness_pairing::try_cursor_relink_lock(&root, uid, &daemon)? else {
        return Ok(());
    };
    let lock_path =
        harness_pairing::worker_lock_path(&root, uid, daemon.process_id, daemon.start_token);
    if let Ok(contents) = std::fs::read_to_string(&lock_path)
        && let Some((pid, start)) = harness_pairing::parse_worker_lock_identity(&contents)
        && pid != std::process::id()
        && harness_pairing::process_matches_identity(pid, start)
    {
        return Ok(());
    }
    if !lock_path.exists() {
        let Ok(lock) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)
        else {
            return Ok(());
        };
        drop(lock);
    }
    let self_start = mez_mux::process::process_parent_identity_for_pid(std::process::id())
        .map_or(0, |identity| identity.start_token);
    let _ = std::fs::write(&lock_path, format!("{}:{self_start}", std::process::id()));
    let _lock = WorkerLock(lock_path);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut idle_since: Option<tokio::time::Instant> = None;
    loop {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let observed = mez_mux::process::process_parent_identity_for_pid(daemon.process_id);
        match relink_daemon_state(&root, uid, &daemon, observed) {
            RelinkDaemonState::Current => {}
            RelinkDaemonState::Gone => break,
            RelinkDaemonState::Unconfirmed => {
                // Do not deliver or discard queued work without native proof.
                idle_since = None;
                tokio::time::sleep_until(
                    deadline.min(tokio::time::Instant::now() + Duration::from_millis(100)),
                )
                .await;
                continue;
            }
        }
        let entries = harness_pairing::read_spool_payloads(
            &root,
            uid,
            daemon.process_id,
            daemon.start_token,
        )?;
        if entries.is_empty() {
            match idle_since {
                Some(since) if since.elapsed() >= Duration::from_millis(300) => break,
                Some(_) => {}
                None => idle_since = Some(tokio::time::Instant::now()),
            }
        } else {
            idle_since = None;
            match tokio::time::timeout_at(deadline, drain_paired(&route, &daemon)).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    record_diagnostic(&root, uid, &daemon, "pairing-storage-unavailable");
                    return Err(error);
                }
                Err(_) => break,
            }
        }
        tokio::time::sleep_until(
            deadline.min(tokio::time::Instant::now() + Duration::from_millis(100)),
        )
        .await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn cursor_relink_preserves_queued_callbacks_until_daemon_loss_is_confirmed() {
        struct SpoolRoot(PathBuf);
        impl Drop for SpoolRoot {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        use std::os::unix::fs::DirBuilderExt;
        let pid = std::process::id();
        let daemon = mez_mux::process::process_parent_identity_for_pid(pid).unwrap();
        let uid = crate::runtime::current_effective_uid();
        let root = std::env::temp_dir().join(format!(
            "mez-cursor-relink-{pid}-{:x}",
            rand::random::<u64>()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let root = SpoolRoot(root);
        let replacement = ProcessParentIdentity {
            start_token: daemon.start_token + 1,
            ..daemon
        };
        let mut queued = Vec::new();
        for event in ["sessionStart", "sessionEnd"] {
            let observation = serde_json::json!({"external_session_id": "s", "event": event});
            let path = harness_pairing::write_spool_payload(
                &root.0,
                uid,
                pid,
                daemon.start_token,
                &observation,
            )
            .unwrap();
            queued.push((path.clone(), std::fs::read(path).unwrap()));
        }
        let other = harness_pairing::write_spool_payload(
            &root.0,
            uid,
            pid,
            replacement.start_token,
            &serde_json::json!({"external_session_id": "other", "event": "sessionStart"}),
        )
        .unwrap();

        assert!(matches!(
            relink_daemon_state(&root.0, uid, &daemon, None),
            RelinkDaemonState::Unconfirmed
        ));
        assert!(matches!(
            relink_daemon_state(&root.0, uid, &daemon, Some(daemon)),
            RelinkDaemonState::Current
        ));
        for (path, bytes) in &queued {
            assert_eq!(&std::fs::read(path).unwrap(), bytes);
        }
        assert!(matches!(
            relink_daemon_state(&root.0, uid, &daemon, Some(replacement)),
            RelinkDaemonState::Gone
        ));
        assert!(queued.iter().all(|(path, _)| !path.exists()));
        assert!(other.is_file());
    }

    #[test]
    fn cursor_hook_ack_requires_the_same_route_event_and_turn() {
        let route = PairingRoute {
            root: PathBuf::from("/config"),
            runtime_root: PathBuf::from("/runtime"),
            token: String::new(),
            original_server: None,
            original_socket: None,
            root_digest: None,
            require_native_server: false,
        };
        let observation =
            serde_json::json!({"external_session_id": "s", "generation_id": "turn-b"});
        let receipt = serde_json::json!({
            "server_instance": "server-b", "pairing_generation": 2,
            "external_session_id": "s", "event": "stop", "generation_id": "turn-b",
            "original_server": "no-original", "no_original": true, "observed": true,
        });
        let accepts = |reply: &serde_json::Value| {
            paired_delivery_complete("stop", &route, 2, "server-b", &observation, reply)
        };
        assert!(accepts(&receipt));
        for (key, wrong) in [
            ("server_instance", serde_json::json!("server-a")),
            ("pairing_generation", serde_json::json!(1)),
            ("external_session_id", serde_json::json!("other")),
            ("event", serde_json::json!("postToolUse")),
            ("generation_id", serde_json::json!("turn-a")),
            ("no_original", serde_json::json!(false)),
        ] {
            let mut reply = receipt.clone();
            reply[key] = wrong;
            assert!(!accepts(&reply), "accepted a mismatched {key}");
        }
    }

    #[test]
    fn cursor_hook_start_ack_can_settle_without_a_local_registration() {
        let route = PairingRoute {
            root: PathBuf::from("/config"),
            runtime_root: PathBuf::from("/runtime"),
            token: String::new(),
            original_server: None,
            original_socket: None,
            root_digest: None,
            require_native_server: false,
        };
        let observation = serde_json::json!({"external_session_id": "s"});
        let mut reply = serde_json::json!({
            "server_instance": "server-b", "pairing_generation": 2,
            "external_session_id": "s", "event": "sessionStart",
            "original_server": "no-original", "no_original": true,
            "protocol": "external-agent/1", "paired": true,
            "registered": false, "observed": true,
        });
        let accepts = |reply: &serde_json::Value| {
            paired_delivery_complete("sessionStart", &route, 2, "server-b", &observation, reply)
        };
        assert!(accepts(&reply));
        reply["observed"] = false.into();
        assert!(!accepts(&reply));
        reply["registered"] = true.into();
        assert!(accepts(&reply));
    }

    #[test]
    fn cursor_hook_malformed_association_does_not_select_no_original() {
        use std::os::unix::ffi::OsStrExt;
        let daemon = ProcessParentIdentity {
            process_id: 10,
            parent_process_id: 1,
            start_token: 20,
        };
        for raw in [b"".as_slice(), b"\xff", b"{}"] {
            assert!(persistent_route(Some(std::ffi::OsStr::from_bytes(raw)), &daemon).is_err());
        }
    }

    /// Exact argv is not an arbitrary permission/control or general CLI bypass.
    #[test]
    fn cursor_hook_exact_argv_rejects_unknown_control_topics() {
        for argv in [
            vec!["mez", "cursor-hook"],
            vec!["mez", "cursor-hook", "preToolUse"],
            vec!["mez", "cursor-hook", "sessionStart", "extra"],
            vec!["mez", "--json", "cursor-hook", "stop"],
        ] {
            assert_eq!(
                run_internal_process(
                    &argv
                        .into_iter()
                        .map(std::ffi::OsString::from)
                        .collect::<Vec<_>>()
                ),
                None
            );
        }
    }
    /// Projected CLI fixtures carry only inert IDs/enums. IDE-only session data,
    /// ambiguous identities and non-interactive fallback generations are not
    /// inferred as supported interactive turns; no guessed usage field forwards.
    #[test]
    fn cursor_hook_projection_is_neutral_private_and_cli_specific() {
        for event in EVENTS {
            let bytes = serde_json::json!({"hook_event_name":event,"session_id":"session-a","conversation_id":"session-a","generation_id":"turn-a","status":"completed","loop_count":0,"reason":"user_close","prompt":"PRIVATE","text":"PRIVATE","transcript_path":"PRIVATE","user_email":"PRIVATE","workspace_roots":["PRIVATE"],"usage":{"input_tokens":99},"context_tokens":5000}).to_string();
            let body = request(event, bytes.as_bytes(), "%1").unwrap().unwrap();
            assert!(!body.contains("PRIVATE"));
            assert!(!body.contains("tokens"));
            let value: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(value["params"]["external_session_id"], "session-a");
        }
        for bytes in [br#"{"hook_event_name":"sessionStart","session_id":"s","composer_mode":"agent"}"#.as_slice(),br#"{"hook_event_name":"sessionStart","session_id":"s","conversation_id":"s","conversation_id":"other"}"#,br#"{"hook_event_name":"sessionStart","session_id":"s","conversation_id":"other"}"#] { assert!(request("sessionStart",bytes,"%1").is_err()); }
        let input = br#"{"hook_event_name":"beforeSubmitPrompt","conversation_id":"s","generation_id":"s"}"#;
        assert!(
            request("beforeSubmitPrompt", input, "%1")
                .unwrap()
                .is_none()
        );
        assert!(request("beforeSubmitPrompt", input, "../pane").is_err());
        assert!(request("stop", &vec![b' '; 65_536], "%1").is_err());
    }
    /// IDE, SDK and guessed expense shapes must not become an ordinary CLI
    /// billing source merely because their field names look familiar. Missing,
    /// explicit zero and nonzero counters all leave the same inert lifecycle
    /// projection. Selected model/provider/request labels and content canaries
    /// cannot grant native identity or leak through this metadata-only helper.
    #[test]
    fn cursor_hook_counter_shapes_cannot_claim_ordinary_cli_usage() {
        let shapes = [
            serde_json::json!({}),
            serde_json::json!({"usage":{"input_tokens":0,"output_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0}}),
            serde_json::json!({"input_tokens":11,"output_tokens":7,"cache_read_tokens":5,"cache_write_tokens":3}),
            serde_json::json!({"usage":{"inputTokens":11,"outputTokens":7,"cacheReadTokens":5,"cacheWriteTokens":3,"totalTokens":26,"reasoningTokens":2}}),
            serde_json::json!({"usage":{"input_tokens":11,"output_tokens":7,"cached_input_tokens":5,"reasoning_output_tokens":2},"context_tokens":999999}),
        ];
        for event in ["afterAgentResponse", "stop"] {
            let original = serde_json::json!({"hook_event_name":event,"conversation_id":"session-a","generation_id":"turn-a","status":"completed","loop_count":0});
            let expected = request(event, original.to_string().as_bytes(), "%1")
                .unwrap()
                .unwrap();
            for shape in &shapes {
                let mut payload = original.clone();
                for (key, value) in shape.as_object().unwrap() {
                    payload[key] = value.clone();
                }
                payload["model"] = "PRIVATE-SELECTED-MODEL".into();
                payload["model_id"] = "PRIVATE-SELECTED-ID".into();
                payload["provider"] = "PRIVATE-PROVIDER".into();
                payload["request_id"] = "PRIVATE-REQUEST".into();
                payload["transcript_path"] = "PRIVATE-PATH".into();
                payload["text"] = "PRIVATE-RESPONSE".into();
                assert_eq!(
                    request(event, payload.to_string().as_bytes(), "%1")
                        .unwrap()
                        .unwrap(),
                    expected
                );
            }
        }
    }

    /// A stop count describes previous hook-driven followups, not a new prompt
    /// or permission to continue the vendor. It cannot alter the observational
    /// projection. Child selectors likewise cannot reuse parent labels to repaint
    /// parent status; all responses remain under the existing neutral helper path.
    #[test]
    fn cursor_hook_followup_history_and_children_cannot_rebind_parent() {
        let original = serde_json::json!({"hook_event_name":"stop","conversation_id":"session-a","generation_id":"turn-a","status":"completed","loop_count":0});
        let expected = request("stop", original.to_string().as_bytes(), "%1")
            .unwrap()
            .unwrap();
        for count in [1, 5, 9_007_199_254_740_991u64] {
            let mut payload = original.clone();
            payload["loop_count"] = count.into();
            assert_eq!(
                request("stop", payload.to_string().as_bytes(), "%1")
                    .unwrap()
                    .unwrap(),
                expected
            );
        }
        for key in [
            "subagent_id",
            "parent_conversation_id",
            "agent_id",
            "subagent_type",
        ] {
            let mut payload = original.clone();
            payload[key] = "PRIVATE-CHILD".into();
            assert!(
                request("stop", payload.to_string().as_bytes(), "%1")
                    .unwrap()
                    .is_none()
            );
        }
        for invalid in [
            serde_json::Value::Null,
            (-1).into(),
            serde_json::json!(1.5),
            serde_json::json!(9_007_199_254_740_992u64),
        ] {
            let mut payload = original.clone();
            payload["loop_count"] = invalid;
            assert!(
                request("stop", payload.to_string().as_bytes(), "%1")
                    .unwrap()
                    .is_none()
            );
        }
    }

    /// The lifecycle transition from nonretaining drain preserves the exact byte
    /// cap, with no extra block consumed while discovering oversized input.
    #[test]
    fn cursor_hook_input_consumes_no_more_than_exact_limit() {
        use std::io::{Read, Write};
        let (mut input, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let task = std::thread::spawn(move || writer.write_all(&vec![b'X'; 73_728]).unwrap());
        assert!(read_input_from(&input).is_err());
        let mut remaining = Vec::new();
        input.read_to_end(&mut remaining).unwrap();
        task.join().unwrap();
        assert_eq!(remaining.len(), 8192);
    }
}
