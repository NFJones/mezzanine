//! Shared owner-private launch association and server-pairing primitives.
//!
//! These values only select a local Mez server candidate. They grant no
//! enrollment, registration, accounting or native process authority; each
//! server independently verifies the receipt, peer UID and persistent vendor
//! process relationship before admitting an observation.

use crate::error::{MezError, Result};
use base64::Engine;
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const ENV_VAR: &str = "MEZ_PAIRING";
pub(crate) const PROTOCOL: &str = "mezzanine-harness-pairing/1";
const MAX_RECEIPT_BYTES: usize = 4096;
const MAX_STATE_BYTES: usize = 8192;

/// Bounded routing envelope inherited by a launched vendor daemon. The root is
/// the shared owner-private config root where launch receipts and pairing state
/// live; runtime_root is the socket directory containing the session registry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct LaunchEnvelope {
    pub(crate) protocol: String,
    pub(crate) root: String,
    pub(crate) runtime_root: String,
    pub(crate) token: String,
    pub(crate) original_server: String,
    pub(crate) original_socket: String,
    pub(crate) session: String,
    pub(crate) window: String,
    pub(crate) pane: String,
}

/// Durable owner-private proof that a daemon was launched from a Mez pane.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct LaunchReceipt {
    pub(crate) protocol: String,
    pub(crate) root: String,
    pub(crate) token: String,
    pub(crate) original_server: String,
    pub(crate) original_socket: String,
    pub(crate) original_server_pid: u32,
    pub(crate) original_server_start_token: u64,
    pub(crate) uid: u32,
    pub(crate) created_at_unix_seconds: u64,
    pub(crate) session: String,
    pub(crate) window: String,
    pub(crate) pane: String,
}

/// Sticky pairing state for one persistent vendor process incarnation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PairingState {
    pub(crate) protocol: String,
    pub(crate) original_server: String,
    pub(crate) original_socket: String,
    pub(crate) current_server: Option<String>,
    pub(crate) current_socket: Option<String>,
    pub(crate) generation: u64,
    pub(crate) token: String,
    pub(crate) daemon_pid: u32,
    pub(crate) daemon_start_token: u64,
}

/// Verified response from one candidate Mez server. The response identifies the
/// server instance, not a requesting client or pane.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProbeReply {
    pub(crate) protocol: String,
    pub(crate) server_instance: String,
    pub(crate) original_server: String,
    pub(crate) original_socket: String,
    pub(crate) created_at_unix_seconds: u64,
    pub(crate) started_at_unix_seconds: u64,
    pub(crate) session_id: String,
    pub(crate) last_attach_at_unix_seconds: Option<u64>,
}

/// Result of one bounded local server probe. Only explicitly confirmed
/// endpoint absence/identity replacement may trigger failover; transient I/O
/// failures never switch the selected target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    Reachable(ProbeReply),
    Disconnected,
    Transient,
    Rejected,
}

pub(crate) fn server_instance_id(
    pid: u32,
    start_token: u64,
    session_id: &str,
    created_at_unix_seconds: u64,
) -> String {
    format!("{pid}:{start_token}:{session_id}:{created_at_unix_seconds}")
}

pub(crate) fn current_process_start_token(pid: u32) -> u64 {
    mez_mux::process::process_parent_identity_for_pid(pid)
        .map_or(0, |identity| identity.start_token)
}

fn ensure_private_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|error| {
        MezError::invalid_state(format!("harness pairing directory unavailable: {error}"))
    })?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
        MezError::invalid_state(format!(
            "harness pairing directory mode unavailable: {error}"
        ))
    })?;
    Ok(())
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| MezError::invalid_args("harness pairing path unavailable"))?;
    ensure_private_directory(parent)?;
    let temporary = parent.join(format!(
        ".tmp-{}-{:x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = match options.open(&temporary) {
        Ok(file) => file,
        Err(_) => return Err(MezError::invalid_state("harness pairing write unavailable")),
    };
    if file.write_all(bytes).is_err() || file.sync_all().is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(MezError::invalid_state("harness pairing write failed"));
    }
    if fs::rename(&temporary, path).is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(MezError::invalid_state("harness pairing publish failed"));
    }
    Ok(())
}

fn read_private(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|_| MezError::forbidden("harness pairing evidence unavailable"))?;
    if !metadata.file_type().is_file()
        || metadata.uid() != crate::runtime::current_effective_uid()
        || metadata.mode() & 0o077 != 0
        || metadata.len() > limit as u64
    {
        return Err(MezError::forbidden("harness pairing evidence unavailable"));
    }
    fs::read(path).map_err(|_| MezError::forbidden("harness pairing evidence unavailable"))
}

fn decode_strict<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let value = crate::protocol::strict_json::decode(bytes)
        .map_err(|_| MezError::forbidden("harness pairing evidence invalid"))?;
    serde_json::from_value(value)
        .map_err(|_| MezError::forbidden("harness pairing evidence invalid"))
}

fn valid_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-%$@#".contains(&byte))
}

pub(crate) fn same_root(left: &str, right: &Path) -> bool {
    let left = Path::new(left);
    if left == right {
        return true;
    }
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Creates one owner-private pane launch receipt and returns the bounded JSON
/// routing envelope inherited by descendants of the launched pane process.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_launch_envelope(
    config_root: &Path,
    runtime_root: &Path,
    socket: &Path,
    session: &str,
    window: &str,
    pane: &str,
    original_server: &str,
    server_pid: u32,
    server_start_token: u64,
    created_at_unix_seconds: u64,
) -> Result<String> {
    if !config_root.is_absolute()
        || !runtime_root.is_absolute()
        || !socket.is_absolute()
        || !valid_identifier(session, 64)
        || !valid_identifier(window, 64)
        || !valid_identifier(pane, 64)
        || !valid_identifier(original_server, 128)
        || server_pid == 0
    {
        return Err(MezError::invalid_args("launch association unavailable"));
    }
    let root_text = config_root
        .to_str()
        .filter(|text| {
            !text.is_empty() && text.len() <= 1024 && !text.chars().any(char::is_control)
        })
        .ok_or_else(|| MezError::invalid_args("launch association root unavailable"))?
        .to_string();
    let runtime_text = runtime_root
        .to_str()
        .filter(|text| {
            !text.is_empty() && text.len() <= 1024 && !text.chars().any(char::is_control)
        })
        .ok_or_else(|| MezError::invalid_args("launch association runtime unavailable"))?
        .to_string();
    let socket_text = socket
        .to_str()
        .filter(|text| {
            !text.is_empty() && text.len() <= 1024 && !text.chars().any(char::is_control)
        })
        .ok_or_else(|| MezError::invalid_args("launch association socket unavailable"))?
        .to_string();
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let receipt = LaunchReceipt {
        protocol: PROTOCOL.into(),
        root: root_text.clone(),
        token: token.clone(),
        original_server: original_server.into(),
        original_socket: socket_text.clone(),
        original_server_pid: server_pid,
        original_server_start_token: server_start_token,
        uid: crate::runtime::current_effective_uid(),
        created_at_unix_seconds,
        session: session.into(),
        window: window.into(),
        pane: pane.into(),
    };
    let receipt_path = config_root
        .join("harness-pairing")
        .join("grants")
        .join(format!("{token}.json"));
    write_private_atomic(
        &receipt_path,
        &serde_json::to_vec(&receipt)
            .map_err(|_| MezError::invalid_state("launch receipt encoding unavailable"))?,
    )?;
    let envelope = LaunchEnvelope {
        protocol: PROTOCOL.into(),
        root: root_text,
        runtime_root: runtime_text,
        token,
        original_server: original_server.into(),
        original_socket: socket_text,
        session: session.into(),
        window: window.into(),
        pane: pane.into(),
    };
    serde_json::to_string(&envelope)
        .map_err(|_| MezError::invalid_state("launch association encoding unavailable"))
}

pub(crate) fn parse_envelope(raw: &str) -> Result<LaunchEnvelope> {
    if raw.len() > 4096 {
        return Err(MezError::invalid_args("launch association unavailable"));
    }
    let value = crate::protocol::strict_json::decode(raw.as_bytes())
        .map_err(|_| MezError::invalid_args("launch association unavailable"))?;
    let envelope: LaunchEnvelope = serde_json::from_value(value)
        .map_err(|_| MezError::invalid_args("launch association unavailable"))?;
    if envelope.protocol != PROTOCOL
        || !valid_token(&envelope.token)
        || !Path::new(&envelope.root).is_absolute()
        || !Path::new(&envelope.runtime_root).is_absolute()
        || !Path::new(&envelope.original_socket).is_absolute()
        || !valid_identifier(&envelope.original_server, 128)
        || !valid_identifier(&envelope.session, 64)
        || !valid_identifier(&envelope.window, 64)
        || !valid_identifier(&envelope.pane, 64)
    {
        return Err(MezError::invalid_args("launch association unavailable"));
    }
    Ok(envelope)
}

pub(crate) fn read_receipt(config_root: &Path, token: &str) -> Result<LaunchReceipt> {
    if !config_root.is_absolute() || !valid_token(token) {
        return Err(MezError::forbidden("launch receipt unavailable"));
    }
    let path = config_root
        .join("harness-pairing")
        .join("grants")
        .join(format!("{token}.json"));
    let bytes = read_private(&path, MAX_RECEIPT_BYTES)?;
    let receipt: LaunchReceipt = decode_strict(&bytes)?;
    if receipt.protocol != PROTOCOL
        || receipt.token != token
        || !same_root(&receipt.root, config_root)
        || receipt.original_server_pid == 0
        || !valid_token(&receipt.token)
        || !valid_identifier(&receipt.original_server, 128)
        || !Path::new(&receipt.original_socket).is_absolute()
        || !valid_identifier(&receipt.session, 64)
        || !valid_identifier(&receipt.window, 64)
        || !valid_identifier(&receipt.pane, 64)
    {
        return Err(MezError::forbidden("launch receipt unavailable"));
    }
    Ok(receipt)
}

pub(crate) fn state_directory(root: &Path) -> PathBuf {
    root.join("harness-pairing").join("state")
}

pub(crate) fn state_file_path(
    root: &Path,
    uid: u32,
    daemon_pid: u32,
    daemon_start_token: u64,
) -> PathBuf {
    state_directory(root).join(format!("{uid}-{daemon_pid}-{daemon_start_token}.json"))
}

pub(crate) fn read_state(path: &Path) -> Result<Option<PairingState>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = read_private(path, MAX_STATE_BYTES)?;
    let state: PairingState = decode_strict(&bytes)?;
    if state.protocol != PROTOCOL || !valid_token(&state.token) || state.generation == 0 {
        return Err(MezError::forbidden("pairing state unavailable"));
    }
    Ok(Some(state))
}

pub(crate) fn write_state(path: &Path, state: &PairingState) -> Result<()> {
    let bytes = serde_json::to_vec(state)
        .map_err(|_| MezError::invalid_state("pairing state encoding unavailable"))?;
    write_private_atomic(path, &bytes)
}

pub(crate) fn source_state_path(root: &Path, owner: &str) -> PathBuf {
    root.join("harness-pairing")
        .join("sources")
        .join(format!("{owner}.json"))
}

pub(crate) fn read_source_state<T: serde::de::DeserializeOwned>(
    path: &Path,
    limit: usize,
) -> Result<Option<T>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = read_private(path, limit)?;
    Ok(Some(decode_strict(&bytes)?))
}

const MAX_SOURCE_STATE_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn write_source_state<T: Serialize>(path: &Path, state: &T) -> Result<()> {
    let bytes = serde_json::to_vec(state)
        .map_err(|_| MezError::invalid_state("source pairing state encoding unavailable"))?;
    if bytes.len() > MAX_SOURCE_STATE_BYTES {
        return Err(MezError::invalid_state(
            "source pairing state exceeds bound",
        ));
    }
    write_private_atomic(path, &bytes)
}

pub(crate) fn source_state_limit() -> usize {
    MAX_SOURCE_STATE_BYTES
}

pub(crate) fn diagnostic_path(
    root: &Path,
    uid: u32,
    daemon_pid: u32,
    daemon_start_token: u64,
) -> PathBuf {
    root.join("harness-pairing")
        .join("diagnostics")
        .join(format!("{uid}-{daemon_pid}-{daemon_start_token}.txt"))
}

/// Publishes one bounded content-free status code for operator diagnostics.
pub(crate) fn write_diagnostic(
    root: &Path,
    uid: u32,
    daemon_pid: u32,
    daemon_start_token: u64,
    code: &str,
) -> Result<()> {
    if code.is_empty()
        || code.len() > 64
        || !code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(MezError::invalid_args("pairing diagnostic unavailable"));
    }
    let path = diagnostic_path(root, uid, daemon_pid, daemon_start_token);
    if let Some(parent) = path.parent() {
        ensure_private_directory(parent)?;
    }
    let mut codes = read_private(&path, 1024)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|text| {
            text.lines()
                .filter(|line| {
                    !line.is_empty()
                        && line.len() <= 64
                        && line.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                        })
                })
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    codes.retain(|existing| existing != code);
    codes.push(code.to_owned());
    if codes.len() > 8 {
        codes.drain(0..codes.len() - 8);
    }
    write_private_atomic(&path, codes.join("\n").as_bytes())
}

pub(crate) fn spool_directory(
    root: &Path,
    uid: u32,
    daemon_pid: u32,
    daemon_start_token: u64,
) -> PathBuf {
    root.join("harness-pairing")
        .join("spool")
        .join(format!("{uid}-{daemon_pid}-{daemon_start_token}"))
}

pub(crate) fn worker_lock_path(
    root: &Path,
    uid: u32,
    daemon_pid: u32,
    daemon_start_token: u64,
) -> PathBuf {
    root.join("harness-pairing")
        .join("workers")
        .join(format!("{uid}-{daemon_pid}-{daemon_start_token}.lock"))
}

const MAX_SPOOL_ENTRIES: usize = 64;
const MAX_SPOOL_BYTES: usize = 4096;

/// Appends one bounded normalized observation to the daemon-keyed spool.
/// The spool holds only short-lived callback fields, never transcript/content.
pub(crate) fn write_spool_payload(
    root: &Path,
    uid: u32,
    daemon_pid: u32,
    daemon_start_token: u64,
    payload: &serde_json::Value,
) -> Result<PathBuf> {
    let bytes = serde_json::to_vec(payload)
        .map_err(|_| MezError::invalid_state("pairing spool encoding unavailable"))?;
    if bytes.len() > MAX_SPOOL_BYTES {
        return Err(MezError::invalid_args("pairing spool entry too large"));
    }
    let directory = spool_directory(root, uid, daemon_pid, daemon_start_token);
    ensure_private_directory(&directory)?;
    let entries = fs::read_dir(&directory)
        .map_err(|_| MezError::invalid_state("pairing spool unavailable"))?
        .filter_map(std::result::Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .count();
    if entries >= MAX_SPOOL_ENTRIES {
        return Err(MezError::new(
            crate::error::MezErrorKind::RateLimited,
            "pairing spool capacity unavailable",
        ));
    }
    static SPOOL_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SPOOL_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let path = directory.join(format!(
        "{nanos:030}-{sequence:010}-{:016x}.json",
        rand::random::<u64>()
    ));
    write_private_atomic(&path, &bytes)?;
    Ok(path)
}

/// Lists spool entries in deterministic chronological order.
pub(crate) fn read_spool_payloads(
    root: &Path,
    uid: u32,
    daemon_pid: u32,
    daemon_start_token: u64,
) -> Result<Vec<(PathBuf, serde_json::Value)>> {
    let directory = spool_directory(root, uid, daemon_pid, daemon_start_token);
    if !directory.exists() {
        return Ok(Vec::new());
    }
    let mut paths = fs::read_dir(&directory)
        .map_err(|_| MezError::invalid_state("pairing spool unavailable"))?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("json"))
        .collect::<Vec<_>>();
    paths.sort();
    if paths.len() > MAX_SPOOL_ENTRIES {
        return Err(MezError::invalid_state("pairing spool exceeds bound"));
    }
    let mut payloads = Vec::with_capacity(paths.len());
    for path in paths {
        let bytes = read_private(&path, MAX_SPOOL_BYTES)?;
        let value: serde_json::Value = decode_strict(&bytes)?;
        if !value.is_object() {
            return Err(MezError::forbidden("pairing spool entry invalid"));
        }
        payloads.push((path, value));
    }
    Ok(payloads)
}

pub(crate) fn remove_spool_payload(path: &Path) -> Result<()> {
    fs::remove_file(path).map_err(|_| MezError::invalid_state("pairing spool cleanup unavailable"))
}

fn probe_body(token: &str) -> Result<String> {
    if !valid_token(token) {
        return Err(MezError::invalid_args("pairing probe unavailable"));
    }
    let body = serde_json::json!({"jsonrpc":"2.0","id":"pairing-probe","method":"agent/external/pairing-probe","params":{"launch_token":token}}).to_string();
    crate::control::validate_control_method_params_schema(
        &crate::control::parse_json_rpc_request(&body)?,
    )?;
    Ok(body)
}

/// Probes one candidate Mez server with a fixed bounded frame. Only a valid
/// `pairing-probe` result is Reachable; endpoint-not-found/refused is explicit
/// Disconnected, while timeouts and unclassified I/O remain Transient.
pub(crate) async fn probe_server(socket: &Path, token: &str, expected_uid: u32) -> ProbeOutcome {
    let Ok(body) = probe_body(token) else {
        return ProbeOutcome::Rejected;
    };
    let frame = crate::control::encode_control_body(&body);
    tokio::time::timeout(Duration::from_millis(500), async {
        let mut stream = match tokio::net::UnixStream::connect(socket).await {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return ProbeOutcome::Disconnected;
            }
            Err(_) => return ProbeOutcome::Transient,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if crate::runtime::authenticated_unix_peer_uid(stream.as_raw_fd(), expected_uid).is_err() {
            return ProbeOutcome::Rejected;
        }
        if stream.write_all(&frame).await.is_err() {
            return ProbeOutcome::Transient;
        }
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let count = match stream.read(&mut buffer).await {
                Ok(0) => return ProbeOutcome::Transient,
                Ok(count) => count,
                Err(_) => return ProbeOutcome::Transient,
            };
            bytes.extend_from_slice(&buffer[..count]);
            if bytes.len() > 8192 {
                return ProbeOutcome::Rejected;
            }
            let Ok((body, consumed)) = crate::control::decode_control_frame(&bytes, 8192) else {
                continue;
            };
            if consumed != bytes.len() {
                return ProbeOutcome::Rejected;
            }
            let Ok(value) = crate::protocol::strict_json::decode(body.as_bytes()) else {
                return ProbeOutcome::Rejected;
            };
            if value.get("jsonrpc").and_then(serde_json::Value::as_str) != Some("2.0")
                || value.get("id").and_then(serde_json::Value::as_str) != Some("pairing-probe")
                || value.get("error").is_some()
                || !value
                    .get("result")
                    .is_some_and(serde_json::Value::is_object)
            {
                return ProbeOutcome::Rejected;
            }
            let reply: ProbeReply = match serde_json::from_value(value["result"].clone()) {
                Ok(reply) => reply,
                Err(_) => return ProbeOutcome::Rejected,
            };
            if reply.protocol != PROTOCOL
                || reply.server_instance.is_empty()
                || reply.server_instance.len() > 512
                || reply.original_server.is_empty()
                || reply.original_server.len() > 128
                || reply.original_socket.is_empty()
                || reply.original_socket.len() > 1024
                || reply.session_id.is_empty()
                || reply.session_id.len() > 128
            {
                return ProbeOutcome::Rejected;
            }
            return ProbeOutcome::Reachable(reply);
        }
    })
    .await
    .unwrap_or(ProbeOutcome::Transient)
}

pub(crate) fn digest(parts: &[&str]) -> String {
    let mut hash = sha2::Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
