//! Neutral ordinary Codex SessionStart admission through fixed local telemetry.
//!
//! Bounded vendor stdin is projected into one exact code-owned creator declaration.
//! Standard MEZ routing selects a candidate, never authority; native writer/parent/
//! root evidence remains daemon-owned. No fd3, credential, general RPC, transcript,
//! subprocess is used. Model callbacks permit two bounded immutable delivery
//! attempts; only a typed durable result acknowledges expense. Replies/errors
//! never reach vendor output. Later
//! SessionEnd retires only its original session; freshness/usage remain separate.

use super::{MezError, Result, SocketSelection, Write};
use crate::integrations::bootstrap::codex::{self, Observation};
use crate::integrations::harness_pairing::{
    self, LaunchEnvelope, PROTOCOL, PairingState, ProbeOutcome, ProbeReply,
};
use crate::storage::registry::{SessionRecord, SessionRegistry};
use mez_mux::process::ProcessParentIdentity;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Runs exact fixed argv before HOME/config/CPU discovery using only a bounded
/// current-thread I/O runtime. Missing route/runtime/input is neutral telemetry
/// loss, not an ordinary CLI error. Non-exact argv retains normal CLI startup.
pub(crate) fn run_internal_process(arguments: &[std::ffi::OsString]) -> Option<u8> {
    if arguments.len() != 2 {
        return None;
    }
    if arguments[1] == "codex-pairing-worker" {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return Some(1);
        };
        return Some(u8::from(runtime.block_on(run_pairing_worker()).is_err()));
    }
    if arguments[1] != "codex-hook" {
        return None;
    }
    let mut stdout = std::io::stdout();
    let pairing = std::env::var(harness_pairing::ENV_VAR).ok();
    let discovery = std::env::var_os("MEZ");
    let socket = match super::env::socket_selection_from_mez(discovery.as_ref()) {
        Ok(Some(socket)) => Some(socket),
        _ => None,
    };
    let paired_daemon = pairing
        .as_deref()
        .is_some_and(|value| !value.is_empty())
        .then(paired_daemon)
        .flatten();
    if (paired_daemon.is_some() || socket.is_some())
        && let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    {
        let result = if let (Some(pairing), Some(daemon)) = (
            pairing.as_deref().filter(|value| !value.is_empty()),
            paired_daemon,
        ) {
            runtime.block_on(run_paired(pairing, daemon, &mut stdout))
        } else {
            let pane = std::env::var("MEZ_PANE").ok();
            match socket.as_ref() {
                Some(socket) => runtime.block_on(run(socket, pane.as_deref(), &mut stdout)),
                None => Ok(()),
            }
        };
        return Some(u8::from(result.is_err()));
    }
    let _ = super::harness_event::read_input_from(&std::io::stdin(), Duration::from_millis(250));
    Some(u8::from(writeln!(stdout, "{{}}").is_err()))
}

/// Refuses unknown/shared native parent modes before IPC, including when the
/// selected server predates its own guard. This is negative filtering only;
/// the server must still prove full original native source/root authority.
fn native_route_eligible(pid: u32) -> bool {
    let Some(identity) = mez_mux::process::process_parent_identity_for_pid(pid) else {
        return false;
    };
    let Some(refused) = mez_mux::process::process_argument_refusal_for_pid(
        identity.parent_process_id,
        codex::topology::shared_server,
    ) else {
        return false;
    };
    !refused && mez_mux::process::process_parent_identity_for_pid(pid) == Some(identity)
}

/// Rebuilds only fixed normalized observation fields, never supplied RPC text.
fn codex_observation_body(params: serde_json::Value) -> Result<String> {
    let body = serde_json::json!({"jsonrpc":"2.0","id":"codex-hook","method":"agent/external/codex-observe","params":params}).to_string();
    crate::control::validate_control_method_params_schema(
        &crate::control::parse_json_rpc_request(&body)?,
    )?;
    Ok(body)
}

/// Rebuilds a normalized initial declaration or original-instance turn callback. The fixed
/// process-local instance label permits inert retry for one qualified creator,
/// not another helper-owned namespace. Child/compact/turn/end events cannot
/// implicitly allocate or revive a producer, and vendor content is discarded.
fn request(bytes: &[u8], pane: &str) -> Result<Option<String>> {
    let observation = codex::normalize("best-effort", bytes)?;
    if observation.is_none() {
        if let Some(child) = codex::children::normalize(bytes)? {
            if pane.len() < 2
                || pane.len() > 64
                || !pane.starts_with('%')
                || !pane[1..].bytes().all(|b| b.is_ascii_digit())
            {
                return Err(MezError::invalid_args("Codex child pane unavailable"));
            }
            return Ok(Some(codex_observation_body(serde_json::json!({
                "pane_id":pane,"external_session_id":child.session,"turn_id":child.turn,
                "event":child.event,"agent_id":child.child,
            }))?));
        }
        if let Some(fact) = codex::request::normalize(bytes)? {
            if pane.len() < 2
                || pane.len() > 64
                || !pane.starts_with('%')
                || !pane[1..].bytes().all(|b| b.is_ascii_digit())
            {
                return Err(MezError::invalid_args("Codex request pane unavailable"));
            }
            let mut params = serde_json::json!({"pane_id":pane,"external_session_id":fact.session,"turn_id":fact.turn});
            if let Some(child) = fact.agent_id {
                params["agent_id"] = child.into();
            }
            match fact.phase {
                codex::request::Phase::Before => params["event"] = "PreModelRequest".into(),
                codex::request::Phase::After { counters, .. } => {
                    params["event"] = "PostModelRequest".into();
                    params["counters"] = serde_json::to_value(counters).map_err(|_| {
                        MezError::invalid_state("Codex normalized counters unavailable")
                    })?;
                }
            }
            return Ok(Some(codex_observation_body(params)?));
        }
        return Ok(None);
    }
    let Some(observation) = observation else {
        return Ok(None);
    };
    if pane.len() < 2
        || pane.len() > 64
        || !pane.starts_with('%')
        || !pane[1..].bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(MezError::invalid_args("Codex observation unavailable"));
    }
    let (method, params) = match observation {
        Observation::SessionReady { session } => {
            // Read only the source enum after bounded unique main normalization.
            let value: serde_json::Value = serde_json::from_slice(bytes)
                .map_err(|_| MezError::invalid_args("Codex observation unavailable"))?;
            let Some(boundary) = value["source"]
                .as_str()
                .filter(|source| matches!(*source, "startup" | "resume" | "clear" | "fork"))
            else {
                return Ok(None);
            };
            (
                "agent/external/curated-enroll",
                serde_json::json!({
                    "pane_id":pane,"harness":"codex","version":"best-effort","display_name":"Codex",
                    "external_session_id":session,"observer_kind":"command-hook","observer_instance":"codex-local-hooks-1",
                    "source_contract":"codex-local-command/1","session_boundary":boundary,
                }),
            )
        }
        Observation::Turn {
            session,
            turn,
            state,
        } => {
            let event = match state {
                "running" => "UserPromptSubmit",
                "ready" => "Stop",
                "interrupted" => "Interrupt",
                _ => return Ok(None),
            };
            (
                "agent/external/codex-observe",
                serde_json::json!({"pane_id":pane,"external_session_id":session,"event":event,"turn_id":turn}),
            )
        }
        Observation::Activity {
            session,
            turn,
            event,
        } => (
            "agent/external/codex-observe",
            serde_json::json!({"pane_id":pane,"external_session_id":session,"event":event,"turn_id":turn}),
        ),
        Observation::SessionEnded { session } => (
            "agent/external/codex-observe",
            serde_json::json!({"pane_id":pane,"external_session_id":session,"event":"SessionEnd"}),
        ),
    };
    let body =
        serde_json::json!({"jsonrpc":"2.0","id":"codex-hook","method":method,"params":params})
            .to_string();
    let parsed = crate::control::parse_json_rpc_request(&body)?;
    crate::control::validate_control_method_params_schema(&parsed)?;
    Ok(Some(body))
}

enum PairedSelection {
    Target { socket: PathBuf, reply: ProbeReply },
    Transient,
    NoServer,
    Rejected,
}

fn paired_daemon() -> Option<ProcessParentIdentity> {
    let self_pid = std::process::id();
    let helper = mez_mux::process::process_parent_identity_for_pid(self_pid)?;
    let daemon_pid = helper.parent_process_id;
    if daemon_pid == 0 {
        return None;
    }
    let daemon = mez_mux::process::process_parent_identity_for_pid(daemon_pid)?;
    let refused = mez_mux::process::process_argument_refusal_for_pid(
        daemon.process_id,
        codex::topology::shared_server,
    )?;
    if !refused
        || mez_mux::process::process_parent_identity_for_pid(self_pid) != Some(helper)
        || mez_mux::process::process_parent_identity_for_pid(daemon_pid) != Some(daemon)
    {
        return None;
    }
    Some(daemon)
}

fn worker_daemon() -> Option<ProcessParentIdentity> {
    paired_daemon()
}

fn paired_observation(bytes: &[u8]) -> Result<Option<serde_json::Value>> {
    let Some(body) = request(bytes, "%1")? else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_str(&body)
        .map_err(|_| MezError::invalid_state("Codex paired observation unavailable"))?;
    let method = value["method"].as_str().unwrap_or_default();
    let mut params = value["params"].clone();
    let object = params
        .as_object_mut()
        .ok_or_else(|| MezError::invalid_state("Codex paired observation unavailable"))?;
    match method {
        "agent/external/curated-enroll" => {
            for key in [
                "pane_id",
                "harness",
                "version",
                "display_name",
                "observer_kind",
                "observer_instance",
                "source_contract",
            ] {
                object.remove(key);
            }
            object.insert("event".into(), "SessionStart".into());
        }
        "agent/external/codex-observe" => {
            object.remove("pane_id");
        }
        _ => return Ok(None),
    }
    if params
        .get("event")
        .and_then(serde_json::Value::as_str)
        .is_none()
    {
        return Ok(None);
    }
    Ok(Some(params))
}

fn state_matches_receipt(
    state: &PairingState,
    envelope: &LaunchEnvelope,
    daemon: &ProcessParentIdentity,
) -> bool {
    state.protocol == PROTOCOL
        && state.token == envelope.token
        && state.original_server == envelope.original_server
        && state.original_socket == envelope.original_socket
        && state.daemon_pid == daemon.process_id
        && state.daemon_start_token == daemon.start_token
}

async fn failover_selection(envelope: &LaunchEnvelope, uid: u32) -> PairedSelection {
    let runtime_root = PathBuf::from(&envelope.runtime_root);
    let Ok(records) = SessionRegistry::new(runtime_root.clone(), uid).list() else {
        return PairedSelection::NoServer;
    };
    let mut candidates = records
        .into_iter()
        .filter(|record| {
            record.socket_path.is_absolute()
                && record.socket_path.parent() == Some(runtime_root.as_path())
        })
        .collect::<Vec<SessionRecord>>();
    candidates.sort_by(|left, right| {
        right
            .created_at_unix_seconds
            .cmp(&left.created_at_unix_seconds)
            .then_with(|| {
                right
                    .last_attach_at_unix_seconds
                    .cmp(&left.last_attach_at_unix_seconds)
            })
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
    if candidates.is_empty() {
        return PairedSelection::NoServer;
    }
    let mut probes = tokio::task::JoinSet::new();
    for record in candidates {
        let socket = record.socket_path.clone();
        let token = envelope.token.clone();
        probes.spawn(async move {
            let outcome = harness_pairing::probe_server(&socket, &token, uid).await;
            (record, outcome)
        });
    }
    let mut reachable = Vec::new();
    let mut saw_transient = false;
    let mut saw_rejected = false;
    while let Some(joined) = probes.join_next().await {
        let Ok((record, outcome)) = joined else {
            continue;
        };
        match outcome {
            ProbeOutcome::Reachable(reply)
                if reply.protocol == PROTOCOL
                    && reply.original_server == envelope.original_server
                    && reply.original_socket == envelope.original_socket
                    && reply.session_id == record.session_id =>
            {
                reachable.push((record, reply));
            }
            ProbeOutcome::Transient => saw_transient = true,
            ProbeOutcome::Rejected => saw_rejected = true,
            _ => {}
        }
    }
    reachable.sort_by(|(left_record, left), (right_record, right)| {
        right
            .started_at_unix_seconds
            .cmp(&left.started_at_unix_seconds)
            .then_with(|| {
                right_record
                    .created_at_unix_seconds
                    .cmp(&left_record.created_at_unix_seconds)
            })
            .then_with(|| {
                right
                    .last_attach_at_unix_seconds
                    .cmp(&left.last_attach_at_unix_seconds)
            })
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
    if let Some((record, reply)) = reachable.into_iter().next() {
        return PairedSelection::Target {
            socket: record.socket_path,
            reply,
        };
    }
    if saw_transient {
        PairedSelection::Transient
    } else if saw_rejected {
        PairedSelection::Rejected
    } else {
        PairedSelection::NoServer
    }
}

async fn resolve_pairing(
    envelope: &LaunchEnvelope,
    daemon: &ProcessParentIdentity,
    state: Option<&PairingState>,
) -> PairedSelection {
    let uid = crate::runtime::current_effective_uid();
    if let Some(state) = state {
        if !state_matches_receipt(state, envelope, daemon) {
            return PairedSelection::Rejected;
        }
        if let (Some(current_server), Some(current_socket)) =
            (state.current_server.as_ref(), state.current_socket.as_ref())
        {
            let socket = PathBuf::from(current_socket);
            match harness_pairing::probe_server(&socket, &envelope.token, uid).await {
                ProbeOutcome::Reachable(reply)
                    if reply.protocol == PROTOCOL
                        && reply.server_instance == *current_server
                        && reply.original_server == envelope.original_server
                        && reply.original_socket == envelope.original_socket =>
                {
                    return PairedSelection::Target { socket, reply };
                }
                ProbeOutcome::Reachable(_) | ProbeOutcome::Disconnected => {
                    return failover_selection(envelope, uid).await;
                }
                ProbeOutcome::Transient => return PairedSelection::Transient,
                ProbeOutcome::Rejected => return PairedSelection::Rejected,
            }
        }
    }
    let original_socket = PathBuf::from(&envelope.original_socket);
    match harness_pairing::probe_server(&original_socket, &envelope.token, uid).await {
        ProbeOutcome::Reachable(reply)
            if reply.protocol == PROTOCOL
                && reply.server_instance == envelope.original_server
                && reply.original_server == envelope.original_server
                && reply.original_socket == envelope.original_socket =>
        {
            PairedSelection::Target {
                socket: original_socket,
                reply,
            }
        }
        ProbeOutcome::Reachable(_) | ProbeOutcome::Disconnected => {
            failover_selection(envelope, uid).await
        }
        ProbeOutcome::Transient => PairedSelection::Transient,
        ProbeOutcome::Rejected => PairedSelection::Rejected,
    }
}

fn persist_selection(
    envelope: &LaunchEnvelope,
    daemon: &ProcessParentIdentity,
    state_path: &Path,
    previous: Option<PairingState>,
    reply: &ProbeReply,
    socket: &Path,
) -> Result<PairingState> {
    let mut state = match previous {
        Some(state) if state_matches_receipt(&state, envelope, daemon) => state,
        Some(_) => return Err(MezError::forbidden("pairing state unavailable")),
        None => PairingState {
            protocol: PROTOCOL.into(),
            original_server: envelope.original_server.clone(),
            original_socket: envelope.original_socket.clone(),
            current_server: None,
            current_socket: None,
            generation: 1,
            token: envelope.token.clone(),
            daemon_pid: daemon.process_id,
            daemon_start_token: daemon.start_token,
            no_original: false,
        },
    };
    if state.current_server.as_deref() != Some(reply.server_instance.as_str()) {
        if state.current_server.is_some() {
            state.generation = state
                .generation
                .checked_add(1)
                .ok_or_else(|| MezError::invalid_state("pairing generation exhausted"))?;
        }
        state.current_server = Some(reply.server_instance.clone());
        state.current_socket = Some(
            socket
                .to_str()
                .ok_or_else(|| MezError::invalid_state("pairing socket unavailable"))?
                .to_string(),
        );
    }
    harness_pairing::write_state(state_path, &state)?;
    Ok(state)
}

fn persist_waiting(
    envelope: &LaunchEnvelope,
    daemon: &ProcessParentIdentity,
    state_path: &Path,
    previous: Option<PairingState>,
) {
    if previous.is_some() {
        return;
    }
    let state = PairingState {
        protocol: PROTOCOL.into(),
        original_server: envelope.original_server.clone(),
        original_socket: envelope.original_socket.clone(),
        current_server: None,
        current_socket: None,
        generation: 1,
        token: envelope.token.clone(),
        daemon_pid: daemon.process_id,
        daemon_start_token: daemon.start_token,
        no_original: false,
    };
    let _ = harness_pairing::write_state(state_path, &state);
}

fn paired_body(
    envelope: &LaunchEnvelope,
    pairing_generation: u64,
    server_instance: &str,
    observation: &serde_json::Value,
) -> Result<String> {
    let mut params = observation.clone();
    let object = params
        .as_object_mut()
        .ok_or_else(|| MezError::invalid_state("paired observation unavailable"))?;
    object.insert("launch_token".into(), envelope.token.clone().into());
    object.insert("pairing_generation".into(), pairing_generation.into());
    object.insert("server_instance".into(), server_instance.to_string().into());
    let body = serde_json::json!({
        "jsonrpc":"2.0",
        "id":"codex-hook",
        "method":"agent/external/codex-paired",
        "params":params,
    })
    .to_string();
    crate::control::validate_control_method_params_schema(
        &crate::control::parse_json_rpc_request(&body)?,
    )?;
    Ok(body)
}

fn paired_delivery_complete(event: &str, reply: &serde_json::Value) -> bool {
    match event {
        "SessionStart" => reply["registered"] == true && reply["paired"] == true,
        "SessionEnd" => reply["retired"] == true,
        "PreModelRequest" => reply["observed"] == true || delivery_complete(Some(event), reply),
        "PostModelRequest" => delivery_complete(Some(event), reply),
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
    envelope: &LaunchEnvelope,
    _daemon: &ProcessParentIdentity,
    pairing_generation: u64,
    server_instance: &str,
    observation: &serde_json::Value,
) -> PairedDelivery {
    let Some(event) = observation.get("event").and_then(serde_json::Value::as_str) else {
        return PairedDelivery::Rejected;
    };
    let Ok(body) = paired_body(envelope, pairing_generation, server_instance, observation) else {
        return PairedDelivery::Rejected;
    };
    let attempts = if matches!(event, "PreModelRequest" | "PostModelRequest") {
        2
    } else {
        1
    };
    for _ in 0..attempts {
        match super::harness_event::exchange_event_result(socket, &body, "codex-hook").await {
            Ok(super::harness_event::EventExchangeResult::Observed(reply)) => {
                if paired_delivery_complete(event, &reply) {
                    return PairedDelivery::Complete;
                }
                return PairedDelivery::Rejected;
            }
            Ok(super::harness_event::EventExchangeResult::Rejected) => {
                return PairedDelivery::Rejected;
            }
            Err(_) => {}
        }
    }
    PairedDelivery::Unavailable
}

fn parse_worker_lock_identity(contents: &str) -> Option<(u32, u64)> {
    let (pid, start) = contents.trim().split_once(':')?;
    let pid = pid.parse::<u32>().ok().filter(|pid| *pid > 0)?;
    let start = start.parse::<u64>().ok().filter(|start| *start > 0)?;
    Some((pid, start))
}

fn process_matches_identity(pid: u32, start: u64) -> bool {
    mez_mux::process::process_parent_identity_for_pid(pid)
        .is_some_and(|identity| identity.process_id == pid && identity.start_token == start)
}

fn record_diagnostic(root: &Path, uid: u32, daemon: &ProcessParentIdentity, code: &str) {
    let _ =
        harness_pairing::write_diagnostic(root, uid, daemon.process_id, daemon.start_token, code);
}

fn spool_payload(root: &Path, uid: u32, daemon: &ProcessParentIdentity, value: &serde_json::Value) {
    if harness_pairing::write_spool_payload(root, uid, daemon.process_id, daemon.start_token, value)
        .is_err()
    {
        record_diagnostic(root, uid, daemon, "spool-overflow");
    } else {
        record_diagnostic(root, uid, daemon, "spool-gap");
    }
}

fn groom_dead_pairing_records(root: &Path, uid: u32) {
    for directory in [
        harness_pairing::state_directory(root),
        root.join("harness-pairing").join("diagnostics"),
        root.join("harness-pairing").join("workers"),
    ] {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.filter_map(std::result::Result::ok) {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(stem) = name
                .strip_suffix(".json")
                .or_else(|| name.strip_suffix(".txt"))
                .or_else(|| name.strip_suffix(".lock"))
            else {
                continue;
            };
            let mut parts = stem.split('-');
            let (Some(file_uid), Some(pid), Some(start)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let (Ok(file_uid), Ok(pid), Ok(start)) = (
                file_uid.parse::<u32>(),
                pid.parse::<u32>(),
                start.parse::<u64>(),
            ) else {
                continue;
            };
            if file_uid != uid || process_matches_identity(pid, start) {
                continue;
            }
            let _ = std::fs::remove_file(&path);
            let spool = harness_pairing::spool_directory(root, uid, pid, start);
            if spool.exists() {
                let _ = std::fs::remove_dir_all(spool);
            }
        }
    }
}

fn spawn_pairing_worker(envelope: &LaunchEnvelope, daemon: &ProcessParentIdentity) {
    let root = Path::new(&envelope.root);
    let lock_path = harness_pairing::worker_lock_path(
        root,
        crate::runtime::current_effective_uid(),
        daemon.process_id,
        daemon.start_token,
    );
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    if lock_path.exists() {
        if let Ok(contents) = std::fs::read_to_string(&lock_path)
            && let Some((pid, start)) = parse_worker_lock_identity(&contents)
            && process_matches_identity(pid, start)
        {
            return;
        }
        if std::fs::metadata(&lock_path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|elapsed| elapsed < Duration::from_secs(5))
        {
            return;
        }
        let _ = std::fs::remove_file(&lock_path);
    }
    let Ok(lock) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock_path)
    else {
        return;
    };
    drop(lock);
    let Ok(executable) = std::env::current_exe() else {
        let _ = std::fs::remove_file(&lock_path);
        return;
    };
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Ok(executable) = CString::new(executable.as_os_str().as_bytes()) else {
            let _ = std::fs::remove_file(&lock_path);
            return;
        };
        let argument = c"codex-pairing-worker";
        let argv = [executable.as_ptr(), argument.as_ptr(), std::ptr::null()];
        // SAFETY: SYS_clone with CLONE_PARENT|SIGCHLD and no child stack behaves
        // like fork while keeping the calling helper's parent (the app-server
        // daemon); the child immediately execs the same fixed binary before any
        // other work. Both C strings and the argv array remain live through the
        // syscall in the shared address space.
        let pid = unsafe {
            libc::syscall(
                libc::SYS_clone,
                libc::CLONE_PARENT | libc::SIGCHLD,
                0_usize,
                0_usize,
                0_usize,
                0_usize,
            )
        };
        if pid == 0 {
            // SAFETY: the child only performs a fixed execve before exiting.
            unsafe {
                let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                if devnull >= 0 {
                    let _ = libc::dup2(devnull, 0);
                    let _ = libc::dup2(devnull, 1);
                    let _ = libc::dup2(devnull, 2);
                    if devnull > 2 {
                        let _ = libc::close(devnull);
                    }
                }
                for descriptor in 3..256 {
                    let _ = libc::close(descriptor);
                }
                libc::execv(executable.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
        }
        if pid < 0 {
            let _ = std::fs::remove_file(&lock_path);
            return;
        }
        let child_pid = pid as u32;
        let start = mez_mux::process::process_parent_identity_for_pid(child_pid)
            .map_or(0, |identity| identity.start_token);
        let _ = std::fs::write(&lock_path, format!("{child_pid}:{start}"));
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = executable;
        let _ = std::fs::remove_file(&lock_path);
    }
}

async fn flush_spool(
    envelope: &LaunchEnvelope,
    daemon: &ProcessParentIdentity,
    pairing_generation: u64,
    server_instance: &str,
    socket: &Path,
) -> bool {
    let uid = crate::runtime::current_effective_uid();
    let Ok(entries) = harness_pairing::read_spool_payloads(
        Path::new(&envelope.root),
        uid,
        daemon.process_id,
        daemon.start_token,
    ) else {
        return false;
    };
    for (path, observation) in entries {
        match deliver_paired(
            socket,
            envelope,
            daemon,
            pairing_generation,
            server_instance,
            &observation,
        )
        .await
        {
            PairedDelivery::Complete | PairedDelivery::Rejected => {
                let _ = harness_pairing::remove_spool_payload(&path);
            }
            PairedDelivery::Unavailable => return false,
        }
    }
    true
}

async fn run_paired<W: Write>(
    raw_envelope: &str,
    daemon: ProcessParentIdentity,
    stdout: &mut W,
) -> Result<()> {
    let Ok(bytes) =
        super::harness_event::read_input_from(&std::io::stdin(), Duration::from_millis(250))
    else {
        writeln!(stdout, "{{}}")?;
        return Ok(());
    };
    let Ok(Some(observation)) = paired_observation(&bytes) else {
        writeln!(stdout, "{{}}")?;
        return Ok(());
    };
    let Ok(envelope) = harness_pairing::parse_envelope(raw_envelope) else {
        writeln!(stdout, "{{}}")?;
        return Ok(());
    };
    let root = PathBuf::from(&envelope.root);
    let uid = crate::runtime::current_effective_uid();
    groom_dead_pairing_records(&root, uid);
    let state_path =
        harness_pairing::state_file_path(&root, uid, daemon.process_id, daemon.start_token);
    let previous = match harness_pairing::read_state(&state_path) {
        Ok(state) => state,
        Err(_) => {
            record_diagnostic(&root, uid, &daemon, "missing-or-expired-association");
            writeln!(stdout, "{{}}")?;
            return Ok(());
        }
    };
    let selection = resolve_pairing(&envelope, &daemon, previous.as_ref()).await;
    match selection {
        PairedSelection::Target { socket, reply } => {
            let rehomed = reply.server_instance != envelope.original_server;
            if let Ok(state) =
                persist_selection(&envelope, &daemon, &state_path, previous, &reply, &socket)
            {
                record_diagnostic(
                    &root,
                    uid,
                    &daemon,
                    if rehomed {
                        "rehomed"
                    } else {
                        "paired-original"
                    },
                );
                let generation = state.generation;
                let spooled = flush_spool(
                    &envelope,
                    &daemon,
                    generation,
                    &reply.server_instance,
                    &socket,
                )
                .await;
                let delivered = if spooled {
                    deliver_paired(
                        &socket,
                        &envelope,
                        &daemon,
                        generation,
                        &reply.server_instance,
                        &observation,
                    )
                    .await
                } else {
                    PairedDelivery::Unavailable
                };
                if delivered == PairedDelivery::Unavailable {
                    spool_payload(&root, uid, &daemon, &observation);
                    spawn_pairing_worker(&envelope, &daemon);
                }
            }
        }
        PairedSelection::Transient => {
            record_diagnostic(&root, uid, &daemon, "waiting-for-server-transient-timeout");
            persist_waiting(&envelope, &daemon, &state_path, previous);
            spool_payload(&root, uid, &daemon, &observation);
            spawn_pairing_worker(&envelope, &daemon);
        }
        PairedSelection::NoServer => {
            record_diagnostic(&root, uid, &daemon, "waiting-for-server");
            persist_waiting(&envelope, &daemon, &state_path, previous);
            spool_payload(&root, uid, &daemon, &observation);
            spawn_pairing_worker(&envelope, &daemon);
        }
        PairedSelection::Rejected => {
            record_diagnostic(&root, uid, &daemon, "stale-or-incompatible-pairing");
        }
    }
    writeln!(stdout, "{{}}")?;
    Ok(())
}

struct WorkerLock(PathBuf);

impl Drop for WorkerLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn run_pairing_worker() -> Result<()> {
    let raw_envelope = std::env::var(harness_pairing::ENV_VAR)
        .map_err(|_| MezError::invalid_args("pairing worker envelope unavailable"))?;
    let envelope = harness_pairing::parse_envelope(&raw_envelope)?;
    let daemon =
        worker_daemon().ok_or_else(|| MezError::forbidden("pairing worker daemon unavailable"))?;
    let root = PathBuf::from(&envelope.root);
    let uid = crate::runtime::current_effective_uid();
    groom_dead_pairing_records(&root, uid);
    let lock_path =
        harness_pairing::worker_lock_path(&root, uid, daemon.process_id, daemon.start_token);
    if let Ok(contents) = std::fs::read_to_string(&lock_path)
        && let Some((pid, start)) = parse_worker_lock_identity(&contents)
        && pid != std::process::id()
        && process_matches_identity(pid, start)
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
    let state_path =
        harness_pairing::state_file_path(&root, uid, daemon.process_id, daemon.start_token);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut idle_since: Option<tokio::time::Instant> = None;
    loop {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        if worker_daemon() != Some(daemon) {
            let spool =
                harness_pairing::spool_directory(&root, uid, daemon.process_id, daemon.start_token);
            if spool.exists() {
                let _ = std::fs::remove_dir_all(spool);
            }
            break;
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
            let previous = harness_pairing::read_state(&state_path).unwrap_or(None);
            match resolve_pairing(&envelope, &daemon, previous.as_ref()).await {
                PairedSelection::Target { socket, reply } => {
                    let rehomed = reply.server_instance != envelope.original_server;
                    if let Ok(state) = persist_selection(
                        &envelope,
                        &daemon,
                        &state_path,
                        previous,
                        &reply,
                        &socket,
                    ) {
                        record_diagnostic(
                            &root,
                            uid,
                            &daemon,
                            if rehomed {
                                "rehomed"
                            } else {
                                "paired-original"
                            },
                        );
                        let _ = flush_spool(
                            &envelope,
                            &daemon,
                            state.generation,
                            &reply.server_instance,
                            &socket,
                        )
                        .await;
                    }
                }
                PairedSelection::Transient => {
                    record_diagnostic(&root, uid, &daemon, "waiting-for-server-transient-timeout");
                }
                PairedSelection::NoServer => {
                    record_diagnostic(&root, uid, &daemon, "waiting-for-server");
                }
                PairedSelection::Rejected => {
                    record_diagnostic(&root, uid, &daemon, "stale-or-incompatible-pairing");
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Performs one same-user exchange, or two immutable model-hook attempts, after finite
/// stdin normalization. No daemon result or credentials are exposed; only
/// writing the required neutral JSON can fail the callback process.
pub(super) async fn run<W: Write>(
    socket: &SocketSelection,
    pane: Option<&str>,
    stdout: &mut W,
) -> Result<()> {
    if let Ok(bytes) =
        super::harness_event::read_input_from(&std::io::stdin(), Duration::from_millis(250))
        && let Some(pane) = pane
        && let Ok(Some(body)) = request(&bytes, pane)
        && native_route_eligible(std::process::id())
    {
        let event = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| value["params"]["event"].as_str().map(str::to_owned));
        let model_request = matches!(
            event.as_deref(),
            Some("PreModelRequest" | "PostModelRequest")
        );
        for _ in 0..if model_request { 2 } else { 1 } {
            if super::harness_event::exchange_result(
                super::selected_socket_path(socket),
                &body,
                "codex-hook",
            )
            .await
            .is_ok_and(|reply| delivery_complete(event.as_deref(), &reply))
            {
                break;
            }
        }
    }
    writeln!(stdout, "{{}}")?;
    Ok(())
}

/// A transport success alone cannot acknowledge incurred request expense.
/// Lifecycle observations have no financial promise; pre callbacks may also
/// carry an older retained report whose durable acknowledgment is sufficient.
fn delivery_complete(event: Option<&str>, reply: &serde_json::Value) -> bool {
    let durable = reply["accepted"] == true
        && reply["durable"] == true
        && reply["applied"].is_boolean()
        && reply["revision"]
            .as_u64()
            .is_some_and(|revision| revision > 0)
        && reply["coverage"]["source"] == "external-reported"
        && reply["coverage"]["reasoning_known"].is_boolean();
    match event {
        Some("PostModelRequest") => durable,
        Some("PreModelRequest") => durable || reply["observed"] == true,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The installed helper's allowlisted lifecycle envelope cannot promote
    /// OTEL completion counters, context occupancy, selected model or supplied
    /// request/source/project selectors into accounting authority. Standalone
    /// completion telemetry is not a callback and produces no control request.
    #[test]
    fn codex_hook_source_safety_never_forwards_unqualified_usage() {
        for event in ["UserPromptSubmit", "Stop", "Interrupt"] {
            let bytes = serde_json::to_vec(&serde_json::json!({
                "hook_event_name":event,"session_id":"session-a","turn_id":"turn-a",
                "stop_hook_active":false,"model":"selected-model","permission_mode":"default",
                "event.name":"codex.sse_event","event.kind":"response.completed",
                "input_token_count":"121","output_token_count":"13","cached_token_count":32,
                "cache_write_token_count":4,"reasoning_token_count":2,
                "last_token_usage":{"total_tokens":5000},"total_token_usage":{"total_tokens":6000},
                "request_id":"PRIVATE","source_witness":"PRIVATE","project":"PRIVATE",
                "last_assistant_message":"PRIVATE","user.email":"PRIVATE","usage":{"input_tokens":999}
            })).unwrap();
            let body = request(&bytes, "%1").unwrap().unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(parsed["method"], "agent/external/codex-observe");
            assert_eq!(
                parsed["params"],
                serde_json::json!({
                    "pane_id":"%1","external_session_id":"session-a","event":event,"turn_id":"turn-a"
                })
            );
            assert!(!body.contains("PRIVATE"));
        }
        assert!(request(br#"{"event.name":"codex.sse_event","event.kind":"response.completed","conversation.id":"session-a","input_token_count":"121"}"#, "%1").is_err());
    }

    /// Early helper recognition is exact, not a broad CLI parser bypass. Other
    /// commands and option-bearing forms keep normal startup/validation; none
    /// of these inputs opens a socket or consumes stdin/configuration.
    #[test]
    fn codex_hook_internal_argv_does_not_capture_other_cli_forms() {
        for argv in [
            vec![],
            vec!["mez"],
            vec!["mez", "version"],
            vec!["mez", "codex-hook", "extra"],
            vec!["mez", "--json", "codex-hook"],
            vec!["mez", "codex-hook", "--help"],
        ] {
            let arguments = argv
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>();
            assert_eq!(run_internal_process(&arguments), None);
        }
    }

    /// Only genuine normalized main-session boundaries become fixed declarations.
    /// Sensitive content, supplied credentials/PIDs and fake counters never enter
    /// transport; Stop/child/compact callbacks are not initial-admission evidence.
    #[test]
    fn codex_hook_frames_are_neutral_and_content_free() {
        for boundary in ["startup", "resume", "clear", "fork"] {
            let bytes = serde_json::json!({"hook_event_name":"SessionStart","session_id":"session-a","source":boundary,
                "prompt":"PRIVATE","transcript_path":"PRIVATE","launch_token":"PRIVATE","pid":123,"usage":{"input_tokens":99}}).to_string();
            let body = request(bytes.as_bytes(), "%1").unwrap().unwrap();
            assert!(!body.contains("PRIVATE"));
            let value: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(value["method"], "agent/external/curated-enroll");
            assert_eq!(value["params"]["source_contract"], "codex-local-command/1");
            assert_eq!(value["params"]["session_boundary"], boundary);
            assert_eq!(value["params"].as_object().unwrap().len(), 9);
        }
        for bytes in [
            br#"{"hook_event_name":"SessionStart","session_id":"session-a","source":"startup","agent_id":"child"}"#.as_slice(),
            br#"{"hook_event_name":"SessionStart","session_id":"session-a","source":"compact"}"#,
        ] { assert!(request(bytes, "%1").unwrap().is_none()); }
        let end = request(br#"{"hook_event_name":"SessionEnd","session_id":"session-a","transcript_path":"PRIVATE"}"#, "%1").unwrap().unwrap();
        let end: serde_json::Value = serde_json::from_str(&end).unwrap();
        assert_eq!(end["params"]["event"], "SessionEnd");
        assert_eq!(end["params"].as_object().unwrap().len(), 3);
        assert!(end["params"].get("turn_id").is_none());
        for event in ["UserPromptSubmit", "Stop", "Interrupt"] {
            let bytes = serde_json::json!({"hook_event_name":event,"session_id":"a","turn_id":"turn","stop_hook_active":false,"prompt":"PRIVATE"}).to_string();
            let body = request(bytes.as_bytes(), "%1").unwrap().unwrap();
            assert!(!body.contains("PRIVATE"));
            let value: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(value["method"], "agent/external/codex-observe");
            assert_eq!(value["params"]["event"], event);
            assert_eq!(value["params"].as_object().unwrap().len(), 4);
        }
    }

    /// Duplicate identity/source fields, malformed/oversized input and invalid
    /// route selectors cannot request native work. No opaque field supplies
    /// general control authority and unsupported events never become a fallback.
    #[test]
    fn codex_hook_requests_reject_ambiguous_input_and_route() {
        for bytes in [
            br#"{"hook_event_name":"SessionStart","session_id":"a","session_id":"b","source":"startup"}"#.as_slice(),
            br#"{"hook_event_name":"SessionStart","session_id":"a","source":"startup","source":"fork"}"#,
            b"{}", b"[]", b"not json",
        ] { assert!(request(bytes, "%1").is_err()); }
        let bytes = br#"{"hook_event_name":"SessionStart","session_id":"a","source":"startup"}"#;
        for pane in ["", "%", "../pane", "%1;command", "%x"] {
            assert!(request(bytes, pane).is_err());
        }
        assert!(request(&vec![b' '; 65_537], "%1").is_err());
    }
    /// Activity must retain its exact event rather than aliasing prompt submit,
    /// which would let an old tool callback admit a new turn. Tool contents and
    /// approval decisions remain absent from the fixed observation capsule.
    #[test]
    fn codex_hook_activity_keeps_exact_event_without_content_or_decisions() {
        for event in ["PreToolUse", "PostToolUse", "PermissionRequest"] {
            let bytes = serde_json::to_vec(&serde_json::json!({"hook_event_name":event,"session_id":"session-a","turn_id":"turn-a",
                "tool_input":{"command":"PRIVATE"},"permission_mode":"bypassPermissions"})).unwrap();
            let body = request(&bytes, "%1").unwrap().unwrap();
            let value: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(value["method"], "agent/external/codex-observe");
            assert_eq!(value["params"]["event"], event);
            assert_eq!(value["params"]["turn_id"], "turn-a");
            assert_eq!(value["params"].as_object().unwrap().len(), 4);
            assert!(!body.contains("PRIVATE") && !body.contains("bypassPermissions"));
        }
    }
    /// Genuine model-hook usage survives failed/cancelled requests while paths,
    /// selected model and error text never leave the bounded projector. A child
    /// fact retains its explicit selector; native Start must authorize association.
    #[test]
    fn codex_hook_model_capsules_keep_only_checked_scope_and_usage() {
        for status in ["completed", "failed", "cancelled"] {
            let mut input = serde_json::json!({"hook_event_name":"PostModelRequest",
                "session_id":"session-a","turn_id":"turn-a","status":status,
                "model":"PRIVATE","cwd":"PRIVATE","error":"PRIVATE",
                "token_usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13}});
            let body = request(&serde_json::to_vec(&input).unwrap(), "%1")
                .unwrap()
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(value["params"]["event"], "PostModelRequest");
            assert_eq!(value["params"]["counters"]["input_tokens"], 10);
            assert!(value["params"]["counters"]["reasoning_tokens"].is_null());
            assert!(!body.contains("PRIVATE"));
            input["agent_id"] = "child-a".into();
            let child_body = request(&serde_json::to_vec(&input).unwrap(), "%1")
                .unwrap()
                .unwrap();
            let child: serde_json::Value = serde_json::from_str(&child_body).unwrap();
            assert_eq!(child["params"]["agent_id"], "child-a");
            assert!(!child_body.contains("PRIVATE"));
        }
    }

    /// A successful socket reply may describe observation or telemetry loss.
    /// Only the shared ledger's typed durable result ends financial retry; both
    /// newly applied and conserved replay acknowledgments satisfy that promise.
    #[test]
    fn codex_hook_model_delivery_requires_typed_durable_acknowledgment() {
        for applied in [true, false] {
            let reply = serde_json::json!({"accepted":true,"durable":true,"applied":applied,
                "revision":1,"coverage":{"source":"external-reported","reasoning_known":false}});
            assert!(delivery_complete(Some("PostModelRequest"), &reply));
            let mut zero_revision = reply.clone();
            zero_revision["revision"] = 0.into();
            assert!(!delivery_complete(Some("PostModelRequest"), &zero_revision));
            for field in ["accepted", "durable", "applied", "revision", "coverage"] {
                let mut incomplete = reply.clone();
                incomplete.as_object_mut().unwrap().remove(field);
                assert!(!delivery_complete(Some("PostModelRequest"), &incomplete));
            }
        }
        let observed = serde_json::json!({"observed":true});
        assert!(!delivery_complete(Some("PostModelRequest"), &observed));
        assert!(delivery_complete(Some("PreModelRequest"), &observed));
        assert!(delivery_complete(Some("Stop"), &observed));
    }
}
