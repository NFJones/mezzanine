//! Shared owner-private launch association and server-pairing primitives.
//!
//! These values only select a local Mez server candidate. They grant no
//! enrollment, registration, accounting or native process authority; each
//! server independently verifies the receipt, peer UID and persistent vendor
//! process relationship before admitting an observation.

use crate::error::{MezError, Result};
use crate::storage::registry::{SessionRecord, SessionRegistry};
use base64::Engine;
use mez_mux::process::ProcessParentIdentity;
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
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
    #[serde(default)]
    pub(crate) no_original: bool,
}

/// Verified response from one candidate Mez server. The response identifies the
/// server instance, not a requesting client or pane.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
    #[serde(default)]
    pub(crate) config_root_digest: Option<String>,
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
    // The file sync precedes rename; sync the directory before acknowledging
    // publication of the name. Failure here may leave a readable record.
    sync_publication_directory(path)
}

fn sync_publication_directory(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| MezError::invalid_args("harness pairing path unavailable"))?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn read_private(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| MezError::forbidden("harness pairing evidence unavailable"))?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file()
        || metadata.uid() != crate::runtime::current_effective_uid()
        || metadata.mode() & 0o077 != 0
        || metadata.len() > limit as u64
    {
        return Err(MezError::forbidden("harness pairing evidence unavailable"));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(MezError::forbidden("harness pairing evidence unavailable"));
    }
    Ok(bytes)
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

/// Reads only the pairing selector from a bounded exec-time environment
/// observation. No other environment data leaves this function. The caller
/// must independently retain and recheck the exact daemon lifetime.
pub(crate) fn observed_launch_envelope(pid: u32) -> Result<Option<LaunchEnvelope>> {
    let unavailable = || MezError::forbidden("Cursor daemon launch association unavailable");
    let entries = mez_mux::process::process_environment_for_pid(pid)
        .ok_or_else(|| MezError::invalid_state("Cursor daemon launch evidence unreadable"))?;
    let mut associations = entries
        .iter()
        .filter(|entry| entry.key == ENV_VAR.as_bytes());
    let Some(entry) = associations.next() else {
        return Ok(None);
    };
    if associations.next().is_some() {
        return Err(unavailable());
    }
    let text = std::str::from_utf8(&entry.value).map_err(|_| unavailable())?;
    parse_envelope(text).map(Some).map_err(|_| unavailable())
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

/// Durable Cursor session fences belong to a daemon incarnation even after
/// its last visible session retires. The caller holds the daemon route lock.
pub(crate) fn cursor_source_state_path(
    root: &Path,
    uid: u32,
    daemon: &ProcessParentIdentity,
    owner: &str,
    capacity: usize,
) -> Result<PathBuf> {
    let directory = cursor_source_directory(root, uid, daemon.process_id, daemon.start_token);
    ensure_private_directory(&directory)?;
    let path = directory.join(format!("{owner}.json"));
    if !path.try_exists()? {
        let mut entries = fs::read_dir(&directory)?;
        for _ in 0..capacity {
            if entries.next().transpose()?.is_none() {
                return Ok(path);
            }
        }
        // This daemon can never reclaim a session fence while live. Report a
        // terminal conflict so a queued new session cannot block existing ones.
        return Err(MezError::conflict(
            "Cursor session fence capacity unavailable",
        ));
    }
    Ok(path)
}

fn cursor_source_directory(root: &Path, uid: u32, pid: u32, start: u64) -> PathBuf {
    root.join("harness-pairing")
        .join("cursor-sources")
        .join(format!("{uid}-{pid}-{start}"))
}

pub(crate) fn read_source_state<T: serde::de::DeserializeOwned>(
    path: &Path,
    limit: usize,
) -> Result<Option<T>> {
    // Only an absent directory entry permits initialization. In particular,
    // a dangling link is existing but unqualified state, not an empty store.
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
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

/// Holds the exact daemon's route and delivery slot across a bounded probe
/// and acknowledgement. Keep the lock inode in place for this incarnation.
pub(crate) fn try_delivery_lock(
    root: &Path,
    uid: u32,
    daemon: &ProcessParentIdentity,
) -> Result<Option<fs::File>> {
    let directory = root.join("harness-pairing").join("delivery");
    let path = directory.join(format!(
        "{uid}-{}-{}.lock",
        daemon.process_id, daemon.start_token
    ));
    try_private_lock(&directory, &path, uid)
}

/// Serializes daemon route publication with each server's source transaction.
/// Unlike the delivery lock, this lock must never span a socket exchange.
pub(crate) fn try_route_lock(
    root: &Path,
    uid: u32,
    daemon: &ProcessParentIdentity,
) -> Result<Option<fs::File>> {
    let directory = root.join("harness-pairing").join("routes");
    let path = directory.join(format!(
        "{uid}-{}-{}.lock",
        daemon.process_id, daemon.start_token
    ));
    try_private_lock(&directory, &path, uid)
}

/// Owns one Cursor relink loop for the daemon. The launch marker used by the
/// spawner is only a throttle; this stable inode is the actual singleton fence.
pub(crate) fn try_cursor_relink_lock(
    root: &Path,
    uid: u32,
    daemon: &ProcessParentIdentity,
) -> Result<Option<fs::File>> {
    try_relink_lock(root, uid, daemon, "cursor-relink")
}

/// Copilot uses the same singleton discipline without changing Cursor's lock path.
pub(crate) fn try_copilot_relink_lock(
    root: &Path,
    uid: u32,
    daemon: &ProcessParentIdentity,
) -> Result<Option<fs::File>> {
    try_relink_lock(root, uid, daemon, "copilot-relink")
}

/// Serializes Copilot enqueue-and-launch with the worker's final empty check
/// and marker release. This lock does not span route probes or delivery.
pub(crate) fn try_copilot_wake_lock(
    root: &Path,
    uid: u32,
    daemon: &ProcessParentIdentity,
) -> Result<Option<fs::File>> {
    try_relink_lock(root, uid, daemon, "copilot-wake")
}

fn try_relink_lock(
    root: &Path,
    uid: u32,
    daemon: &ProcessParentIdentity,
    namespace: &str,
) -> Result<Option<fs::File>> {
    let directory = root.join("harness-pairing").join(namespace);
    let path = directory.join(format!(
        "{uid}-{}-{}.lock",
        daemon.process_id, daemon.start_token
    ));
    try_private_lock(&directory, &path, uid)
}

fn try_private_lock(directory: &Path, path: &Path, uid: u32) -> Result<Option<fs::File>> {
    ensure_private_directory(directory)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(MezError::forbidden("pairing delivery lock unavailable"));
    }
    match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(error) => Err(std::io::Error::from(error).into()),
    }
}

const MAX_SPOOL_ENTRIES: usize = 64;
const MAX_SPOOL_BYTES: usize = 4096;

#[derive(Debug)]
pub(crate) enum SpoolAppendError {
    Busy,
    Full,
    Unavailable,
}

/// Appends one bounded normalized observation to the daemon-keyed spool.
/// The spool holds only short-lived callback fields, never transcript/content.
pub(crate) fn write_spool_payload(
    root: &Path,
    uid: u32,
    daemon_pid: u32,
    daemon_start_token: u64,
    payload: &serde_json::Value,
) -> std::result::Result<PathBuf, SpoolAppendError> {
    let bytes = serde_json::to_vec(payload).map_err(|_| SpoolAppendError::Unavailable)?;
    if bytes.len() > MAX_SPOOL_BYTES {
        return Err(SpoolAppendError::Unavailable);
    }
    let directory = spool_directory(root, uid, daemon_pid, daemon_start_token);
    let lock_path = directory.join("append.lock");
    let deadline = std::time::Instant::now() + Duration::from_millis(30);
    let _append = loop {
        match try_private_lock(&directory, &lock_path, uid) {
            Ok(Some(lock)) => break lock,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(None) => return Err(SpoolAppendError::Busy),
            Err(_) => return Err(SpoolAppendError::Unavailable),
        }
    };
    let mut count = 0;
    let mut last = 0_u128;
    for entry in fs::read_dir(&directory).map_err(|_| SpoolAppendError::Unavailable)? {
        let entry = entry.map_err(|_| SpoolAppendError::Unavailable)?;
        if entry.path().extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        count += 1;
        if count >= MAX_SPOOL_ENTRIES {
            return Err(SpoolAppendError::Full);
        }
        let name = entry.file_name();
        let sequence = name
            .to_str()
            .and_then(|name| name.split_once('-'))
            .and_then(|(prefix, _)| prefix.parse::<u128>().ok())
            .filter(|sequence| *sequence < 10_u128.pow(30) - 1)
            .ok_or(SpoolAppendError::Unavailable)?;
        last = last.max(sequence);
    }
    static SPOOL_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SPOOL_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
        .max(last + 1);
    // Serialized appends follow every still-pending entry even if wall time
    // goes backwards. A concurrent drain can only take entries out of order's head.
    let path = directory.join(format!(
        "{nanos:030}-{sequence:010}-{:016x}.json",
        rand::random::<u64>()
    ));
    write_private_atomic(&path, &bytes).map_err(|_| SpoolAppendError::Unavailable)?;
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
    let unavailable = || MezError::invalid_state("pairing spool unavailable");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(unavailable()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry.map_err(|_| unavailable())?.path();
        if path.extension().and_then(|extension| extension.to_str()) == Some("json") {
            paths.push(path);
            if paths.len() > MAX_SPOOL_ENTRIES {
                return Err(MezError::invalid_state("pairing spool exceeds bound"));
            }
        }
    }
    paths.sort();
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

/// After an exact managed Copilot receipt, publish the removal before sending
/// a later event. If the sync fails, the caller must stop draining this batch.
pub(crate) fn remove_copilot_spool_payload(path: &Path) -> Result<()> {
    remove_spool_payload(path)?;
    sync_publication_directory(path)
        .map_err(|_| MezError::invalid_state("Copilot spool removal not confirmed"))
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

fn no_original_probe_body() -> Result<String> {
    let body = serde_json::json!({"jsonrpc":"2.0","id":"pairing-probe","method":"agent/external/pairing-probe","params":{"no_original":true}}).to_string();
    crate::control::validate_control_method_params_schema(
        &crate::control::parse_json_rpc_request(&body)?,
    )?;
    Ok(body)
}

/// Stable digest of one canonical local config-root spelling for compatibility
/// checks between a pairing helper and candidate Mez servers.
pub(crate) fn root_digest(root: &Path) -> String {
    use sha2::Digest;
    use std::os::unix::ffi::OsStrExt;
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let bytes = canonical.as_os_str().as_bytes();
    let mut hash = sha2::Sha256::new();
    hash.update(b"harness-pairing-root/1");
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn valid_root_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// Probes one candidate Mez server with a fixed bounded frame. Only a valid
/// `pairing-probe` result is Reachable; endpoint-not-found/refused is explicit
/// Disconnected, while timeouts and unclassified I/O remain Transient.
async fn probe_server_body(
    socket: &Path,
    body: &str,
    expected_uid: u32,
    expected_root_digest: Option<&str>,
    require_native_server: bool,
) -> ProbeOutcome {
    let frame = crate::control::encode_control_body(body);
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
        let origin = if require_native_server {
            match crate::runtime::capture_unix_origin(stream.as_raw_fd(), expected_uid) {
                Ok(origin) => Some(std::sync::Arc::new(origin)),
                Err(_) => return ProbeOutcome::Rejected,
            }
        } else if crate::runtime::authenticated_unix_peer_uid(stream.as_raw_fd(), expected_uid)
            .is_err()
        {
            return ProbeOutcome::Rejected;
        } else {
            None
        };
        // Arm credentials before the request can elicit any response bytes.
        if origin.is_some()
            && crate::runtime::enable_unix_writer_credentials(stream.as_raw_fd()).is_err()
        {
            return ProbeOutcome::Rejected;
        }
        if stream.write_all(&frame).await.is_err() {
            return ProbeOutcome::Transient;
        }
        let mut qualified;
        let reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send) = if let Some(origin) = &origin {
            qualified = crate::runtime::UnixOriginStream::new(&mut stream, Some(origin.clone()));
            &mut qualified
        } else {
            &mut stream
        };
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let count = match reader.read(&mut buffer).await {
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
                || reply
                    .config_root_digest
                    .as_deref()
                    .is_some_and(|digest| !valid_root_digest(digest))
                || expected_root_digest
                    .is_some_and(|expected| reply.config_root_digest.as_deref() != Some(expected))
            {
                return ProbeOutcome::Rejected;
            }
            // Neither a different reply writer nor a mismatched instance can
            // establish that the original paired server was replaced.
            if let Some(origin) = &origin {
                if !origin.writer_confirmed() {
                    return ProbeOutcome::Rejected;
                }
                let Ok(identity) = origin.reobserve() else {
                    return ProbeOutcome::Transient;
                };
                if reply.server_instance
                    != server_instance_id(
                        identity.process_id,
                        identity.start_token,
                        &reply.session_id,
                        reply.created_at_unix_seconds,
                    )
                {
                    return ProbeOutcome::Rejected;
                }
            }
            return ProbeOutcome::Reachable(reply);
        }
    })
    .await
    .unwrap_or(ProbeOutcome::Transient)
}

pub(crate) async fn probe_server(socket: &Path, token: &str, expected_uid: u32) -> ProbeOutcome {
    let Ok(body) = probe_body(token) else {
        return ProbeOutcome::Rejected;
    };
    probe_server_body(socket, &body, expected_uid, None, false).await
}

/// Probes an original receipt-bearing server while requiring the exact
/// compatible config/accounting/trust root digest advertised by the helper.
pub(crate) async fn probe_server_with_root(
    socket: &Path,
    token: &str,
    expected_uid: u32,
    expected_root_digest: Option<&str>,
) -> ProbeOutcome {
    if expected_root_digest.is_some_and(|digest| !valid_root_digest(digest)) {
        return ProbeOutcome::Rejected;
    }
    let Ok(body) = probe_body(token) else {
        return ProbeOutcome::Rejected;
    };
    probe_server_body(socket, &body, expected_uid, expected_root_digest, false).await
}

/// Probes one candidate server for a preexisting persistent daemon without a
/// launch receipt. Only a same-UID server with a matching config-root digest
/// and fixed protocol reply is reachable.
pub(crate) async fn probe_server_no_original(
    socket: &Path,
    expected_uid: u32,
    expected_root_digest: &str,
) -> ProbeOutcome {
    if !valid_root_digest(expected_root_digest) {
        return ProbeOutcome::Rejected;
    }
    let Ok(body) = no_original_probe_body() else {
        return ProbeOutcome::Rejected;
    };
    probe_server_body(
        socket,
        &body,
        expected_uid,
        Some(expected_root_digest),
        false,
    )
    .await
}

#[derive(Debug, Clone)]
pub(crate) struct PairingRoute {
    pub(crate) root: PathBuf,
    pub(crate) runtime_root: PathBuf,
    pub(crate) token: String,
    pub(crate) original_server: Option<String>,
    pub(crate) original_socket: Option<String>,
    pub(crate) root_digest: Option<String>,
    /// Require the Linux socket-origin lifetime for every probe in this route.
    pub(crate) require_native_server: bool,
}

impl PairingRoute {
    pub(crate) fn from_envelope(envelope: &LaunchEnvelope) -> Self {
        let root = PathBuf::from(&envelope.root);
        let root_digest = root_digest(&root);
        Self {
            root,
            runtime_root: PathBuf::from(&envelope.runtime_root),
            token: envelope.token.clone(),
            original_server: Some(envelope.original_server.clone()),
            original_socket: Some(envelope.original_socket.clone()),
            root_digest: Some(root_digest),
            require_native_server: false,
        }
    }

    pub(crate) fn no_original(
        root: PathBuf,
        runtime_root: PathBuf,
        daemon: &ProcessParentIdentity,
    ) -> Self {
        Self::no_original_in_domain(root, runtime_root, daemon, cursor_no_original_token)
    }

    /// Copilot must not adopt a synthetic launch token issued for Cursor.
    pub(crate) fn copilot_no_original(
        root: PathBuf,
        runtime_root: PathBuf,
        daemon: &ProcessParentIdentity,
    ) -> Self {
        let mut route =
            Self::no_original_in_domain(root, runtime_root, daemon, |root, uid, daemon| {
                no_original_token("copilot-no-original-pairing/1", root, uid, daemon)
            });
        route.require_native_server = true;
        route
    }

    fn no_original_in_domain(
        root: PathBuf,
        runtime_root: PathBuf,
        daemon: &ProcessParentIdentity,
        token_for: fn(&str, u32, &ProcessParentIdentity) -> String,
    ) -> Self {
        let root_digest = root_digest(&root);
        let token = token_for(
            &root_digest,
            crate::runtime::current_effective_uid(),
            daemon,
        );
        Self {
            root,
            runtime_root,
            token,
            original_server: None,
            original_socket: None,
            root_digest: Some(root_digest),
            require_native_server: false,
        }
    }

    pub(crate) fn is_no_original(&self) -> bool {
        self.original_server.is_none()
    }
}

pub(crate) fn cursor_no_original_token(
    root_digest: &str,
    uid: u32,
    daemon: &ProcessParentIdentity,
) -> String {
    no_original_token("cursor-no-original-pairing/1", root_digest, uid, daemon)
}

fn no_original_token(
    domain: &str,
    root_digest: &str,
    uid: u32,
    daemon: &ProcessParentIdentity,
) -> String {
    synthetic_token(&[
        domain,
        root_digest,
        &uid.to_string(),
        &daemon.process_id.to_string(),
        &daemon.start_token.to_string(),
    ])
}

fn synthetic_token(parts: &[&str]) -> String {
    let hex = digest(parts);
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    let bytes: Vec<u8> = pairs
        .iter()
        .filter_map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|text| u8::from_str_radix(text, 16).ok())
        })
        .collect();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn state_matches_route(
    state: &PairingState,
    route: &PairingRoute,
    daemon: &ProcessParentIdentity,
) -> bool {
    state.protocol == PROTOCOL
        && state.token == route.token
        && state.no_original == route.is_no_original()
        && state.daemon_pid == daemon.process_id
        && state.daemon_start_token == daemon.start_token
        && match (&route.original_server, &route.original_socket) {
            (Some(server), Some(socket)) => {
                !state.no_original
                    && state.original_server == *server
                    && state.original_socket == *socket
            }
            _ => {
                state.no_original
                    && state.original_server == "no-original"
                    && state.original_socket.is_empty()
            }
        }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PairedSelection {
    Target { socket: PathBuf, reply: ProbeReply },
    Transient,
    NoServer,
    Rejected,
}

async fn probe_route_candidate(socket: &Path, route: &PairingRoute, uid: u32) -> ProbeOutcome {
    if route.require_native_server {
        let Some(root_digest) = route
            .root_digest
            .as_deref()
            .filter(|digest| valid_root_digest(digest))
        else {
            return ProbeOutcome::Rejected;
        };
        let body = if route.is_no_original() {
            no_original_probe_body()
        } else {
            probe_body(&route.token)
        };
        let Ok(body) = body else {
            return ProbeOutcome::Rejected;
        };
        return probe_server_body(socket, &body, uid, Some(root_digest), true).await;
    }
    if route.is_no_original() {
        probe_server_no_original(
            socket,
            uid,
            route.root_digest.as_deref().unwrap_or_default(),
        )
        .await
    } else {
        probe_server_with_root(socket, &route.token, uid, route.root_digest.as_deref()).await
    }
}

fn reply_matches_original(reply: &ProbeReply, route: &PairingRoute) -> bool {
    let digest_matches = match (&route.root_digest, &reply.config_root_digest) {
        (Some(expected), Some(actual)) => expected == actual,
        _ => false,
    };
    if !digest_matches {
        return false;
    }
    match (&route.original_server, &route.original_socket) {
        (Some(server), Some(socket)) => {
            reply.protocol == PROTOCOL
                && reply.original_server == *server
                && reply.original_socket == *socket
        }
        _ => reply.protocol == PROTOCOL,
    }
}

async fn failover_selection(route: &PairingRoute, uid: u32) -> PairedSelection {
    let Ok(records) = SessionRegistry::new(route.runtime_root.clone(), uid).list() else {
        return PairedSelection::NoServer;
    };
    let mut candidates = records
        .into_iter()
        .filter(|record| {
            record.socket_path.is_absolute()
                && record.socket_path.parent() == Some(route.runtime_root.as_path())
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
        let route = route.clone();
        probes.spawn(async move {
            let outcome = probe_route_candidate(&socket, &route, uid).await;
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
                if reply_matches_original(&reply, route)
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

pub(crate) async fn resolve_pairing_route(
    route: &PairingRoute,
    daemon: &ProcessParentIdentity,
    state: Option<&PairingState>,
) -> PairedSelection {
    let uid = crate::runtime::current_effective_uid();
    if let Some(state) = state {
        if !state_matches_route(state, route, daemon) {
            return PairedSelection::Rejected;
        }
        if let (Some(current_server), Some(current_socket)) =
            (state.current_server.as_ref(), state.current_socket.as_ref())
        {
            let socket = PathBuf::from(current_socket);
            match probe_route_candidate(&socket, route, uid).await {
                ProbeOutcome::Reachable(reply)
                    if reply_matches_original(&reply, route)
                        && reply.server_instance == *current_server =>
                {
                    return PairedSelection::Target { socket, reply };
                }
                ProbeOutcome::Reachable(_) | ProbeOutcome::Disconnected => {
                    return failover_selection(route, uid).await;
                }
                ProbeOutcome::Transient => return PairedSelection::Transient,
                ProbeOutcome::Rejected => return PairedSelection::Rejected,
            }
        }
    }
    if let (Some(original_server), Some(original_socket)) =
        (&route.original_server, &route.original_socket)
    {
        let original_socket = PathBuf::from(original_socket);
        match probe_route_candidate(&original_socket, route, uid).await {
            ProbeOutcome::Reachable(reply)
                if reply_matches_original(&reply, route)
                    && reply.server_instance == *original_server
                    && reply.original_socket == *original_socket =>
            {
                return PairedSelection::Target {
                    socket: original_socket,
                    reply,
                };
            }
            ProbeOutcome::Reachable(_) | ProbeOutcome::Disconnected => {
                return failover_selection(route, uid).await;
            }
            ProbeOutcome::Transient => return PairedSelection::Transient,
            ProbeOutcome::Rejected => return PairedSelection::Rejected,
        }
    }
    failover_selection(route, uid).await
}

pub(crate) fn persist_pairing_selection(
    route: &PairingRoute,
    daemon: &ProcessParentIdentity,
    state_path: &Path,
    previous: Option<PairingState>,
    reply: &ProbeReply,
    socket: &Path,
) -> Result<PairingState> {
    let mut state = match previous {
        Some(state) if state_matches_route(&state, route, daemon) => state,
        Some(_) => return Err(MezError::forbidden("pairing state unavailable")),
        None => PairingState {
            protocol: PROTOCOL.into(),
            original_server: route
                .original_server
                .clone()
                .unwrap_or_else(|| "no-original".into()),
            original_socket: route.original_socket.clone().unwrap_or_default(),
            current_server: None,
            current_socket: None,
            generation: 1,
            token: route.token.clone(),
            daemon_pid: daemon.process_id,
            daemon_start_token: daemon.start_token,
            no_original: route.is_no_original(),
        },
    };
    let socket = socket
        .to_str()
        .ok_or_else(|| MezError::invalid_state("pairing socket unavailable"))?;
    if state.current_server.as_deref() != Some(reply.server_instance.as_str())
        || state.current_socket.as_deref() != Some(socket)
    {
        if state.current_server.is_some() {
            state.generation = state
                .generation
                .checked_add(1)
                .ok_or_else(|| MezError::invalid_state("pairing generation exhausted"))?;
        }
        state.current_server = Some(reply.server_instance.clone());
        state.current_socket = Some(socket.to_owned());
        write_state(state_path, &state)?;
    } else {
        // A prior rename can be visible after an unsuccessful directory sync.
        // Confirm the existing name before sending events on that generation.
        sync_publication_directory(state_path)?;
    }
    Ok(state)
}

pub(crate) fn persist_pairing_waiting(
    route: &PairingRoute,
    daemon: &ProcessParentIdentity,
    state_path: &Path,
    previous: Option<PairingState>,
) {
    if previous.is_some() {
        return;
    }
    let state = PairingState {
        protocol: PROTOCOL.into(),
        original_server: route
            .original_server
            .clone()
            .unwrap_or_else(|| "no-original".into()),
        original_socket: route.original_socket.clone().unwrap_or_default(),
        current_server: None,
        current_socket: None,
        generation: 1,
        token: route.token.clone(),
        daemon_pid: daemon.process_id,
        daemon_start_token: daemon.start_token,
        no_original: route.is_no_original(),
    };
    let _ = write_state(state_path, &state);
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

pub(crate) fn parse_worker_lock_identity(contents: &str) -> Option<(u32, u64)> {
    let (pid, start) = contents.trim().split_once(':')?;
    let pid = pid.parse::<u32>().ok().filter(|pid| *pid > 0)?;
    let start = start.parse::<u64>().ok().filter(|start| *start > 0)?;
    Some((pid, start))
}

pub(crate) fn process_matches_identity(pid: u32, start: u64) -> bool {
    mez_mux::process::process_parent_identity_for_pid(pid)
        .is_some_and(|identity| identity.process_id == pid && identity.start_token == start)
}

fn pairing_record_directories(root: &Path) -> [PathBuf; 8] {
    [
        state_directory(root),
        root.join("harness-pairing").join("diagnostics"),
        root.join("harness-pairing").join("workers"),
        root.join("harness-pairing").join("delivery"),
        root.join("harness-pairing").join("routes"),
        root.join("harness-pairing").join("cursor-relink"),
        root.join("harness-pairing").join("copilot-relink"),
        root.join("harness-pairing").join("copilot-wake"),
    ]
}

fn incarnation_is_gone(pid: u32, start: u64) -> bool {
    incarnation_is_gone_with_identity(
        pid,
        start,
        mez_mux::process::process_parent_identity_for_pid(pid),
    )
}

pub(crate) fn incarnation_is_gone_with_identity(
    pid: u32,
    start: u64,
    identity: Option<ProcessParentIdentity>,
) -> bool {
    if let Some(identity) = identity {
        return identity.start_token != start;
    }
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // An unreadable native record isn't exit evidence. A zero-signal probe
    // does not alter the process; only ESRCH confirms absence.
    pid > 0
        && unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

pub(crate) fn groom_dead_pairing_records(root: &Path, uid: u32) {
    groom_pairing_records(root, uid, incarnation_is_gone);
}

/// The caller has positive exit evidence for this exact incarnation.
pub(crate) fn groom_exited_pairing_incarnation(root: &Path, uid: u32, pid: u32, start: u64) {
    groom_pairing_records(root, uid, |candidate_pid, candidate_start| {
        (candidate_pid, candidate_start) == (pid, start)
    });
    remove_pairing_incarnation_directories(root, uid, pid, start);
}

fn remove_pairing_incarnation_directories(root: &Path, uid: u32, pid: u32, start: u64) {
    let _ = fs::remove_dir_all(spool_directory(root, uid, pid, start));
    let _ = fs::remove_dir_all(cursor_source_directory(root, uid, pid, start));
}

fn groom_pairing_records(root: &Path, uid: u32, is_gone: impl Fn(u32, u64) -> bool) {
    for directory in pairing_record_directories(root) {
        let Ok(entries) = fs::read_dir(&directory) else {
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
            if file_uid != uid || !is_gone(pid, start) {
                continue;
            }
            let _ = fs::remove_file(&path);
            remove_pairing_incarnation_directories(root, uid, pid, start);
        }
    }
}

/// Spawns one fixed on-demand pairing worker with the daemon as its parent.
/// No authority is transferred: the worker can only retry bounded resolver
/// delivery for the same daemon-keyed spool.
pub(crate) fn spawn_pairing_worker(
    root: &Path,
    uid: u32,
    daemon: &ProcessParentIdentity,
    argument: &'static std::ffi::CStr,
) {
    let lock_path = worker_lock_path(root, uid, daemon.process_id, daemon.start_token);
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    if lock_path.exists() {
        if let Ok(contents) = fs::read_to_string(&lock_path)
            && let Some((pid, start)) = parse_worker_lock_identity(&contents)
            && process_matches_identity(pid, start)
        {
            return;
        }
        if fs::metadata(&lock_path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|elapsed| elapsed < Duration::from_secs(5))
        {
            return;
        }
        let _ = fs::remove_file(&lock_path);
    }
    let Ok(lock) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock_path)
    else {
        return;
    };
    drop(lock);
    let Ok(executable) = std::env::current_exe() else {
        let _ = fs::remove_file(&lock_path);
        return;
    };
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Ok(executable) = CString::new(executable.as_os_str().as_bytes()) else {
            let _ = fs::remove_file(&lock_path);
            return;
        };
        let argv = [executable.as_ptr(), argument.as_ptr(), std::ptr::null()];
        // SAFETY: SYS_clone with CLONE_PARENT|SIGCHLD and no child stack behaves
        // like fork while keeping the calling helper's parent (the persistent
        // daemon); the child immediately execs the fixed binary. All C strings
        // and argv stay live through the syscall in the shared address space.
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
            let _ = fs::remove_file(&lock_path);
            return;
        }
        let child_pid = pid as u32;
        let start = mez_mux::process::process_parent_identity_for_pid(child_pid)
            .map_or(0, |identity| identity.start_token);
        let _ = fs::write(&lock_path, format!("{child_pid}:{start}"));
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = argument;
        let _ = executable;
        let _ = fs::remove_file(&lock_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn temporary_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "mez-pairing-{name}-{}-{:x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    fn registry_record(
        session_id: &str,
        runtime_root: &Path,
        created_at_unix_seconds: u64,
        last_attach_at_unix_seconds: Option<u64>,
    ) -> SessionRecord {
        SessionRecord {
            record_version: 2,
            control_version: 2,
            session_id: session_id.into(),
            name: "default".into(),
            state: crate::storage::registry::RegistrySessionState::Running,
            socket_path: runtime_root.join(format!("{session_id}.sock")),
            created_at_unix_seconds,
            last_attach_at_unix_seconds,
            window_count: 1,
            attached_client_count: 1,
            attached_primary_count: 0,
            max_attached_primaries: 16,
            layout_owner_client_id: None,
            accepts_primary: false,
            authoritative_columns: 80,
            authoritative_rows: 24,
        }
    }

    #[derive(Clone)]
    enum ProbeBehavior {
        Reply(ProbeReply),
        Stall,
    }

    fn spawn_probe_server(socket: &Path, behavior: ProbeBehavior) -> tokio::task::JoinHandle<()> {
        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::UnixListener::from_std(listener).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let behavior = behavior.clone();
                tokio::spawn(async move {
                    if matches!(behavior, ProbeBehavior::Stall) {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        return;
                    }
                    let mut bytes = Vec::new();
                    let mut buffer = [0u8; 4096];
                    while let Ok(count) = stream.read(&mut buffer).await {
                        if count == 0 {
                            break;
                        }
                        bytes.extend_from_slice(&buffer[..count]);
                        if let Ok((body, consumed)) =
                            crate::control::decode_control_frame(&bytes, 8192)
                            && consumed == bytes.len()
                        {
                            let ProbeBehavior::Reply(reply) = &behavior else {
                                return;
                            };
                            let value = serde_json::json!({
                                "jsonrpc":"2.0",
                                "id":"pairing-probe",
                                "result":reply,
                            });
                            let _ = stream
                                .write_all(&crate::control::encode_control_body(&value.to_string()))
                                .await;
                            let _ = body;
                            break;
                        }
                    }
                });
            }
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the fixture varies independent wire and ranking fields"
    )]
    fn probe_reply(
        server_instance: &str,
        original_server: &str,
        original_socket: &Path,
        session_id: &str,
        started_at: u64,
        created_at: u64,
        last_attach: Option<u64>,
        digest: &str,
    ) -> ProbeReply {
        ProbeReply {
            protocol: PROTOCOL.into(),
            server_instance: server_instance.into(),
            original_server: original_server.into(),
            original_socket: original_socket.to_string_lossy().into_owned(),
            created_at_unix_seconds: created_at,
            started_at_unix_seconds: started_at,
            session_id: session_id.into(),
            last_attach_at_unix_seconds: last_attach,
            config_root_digest: Some(digest.into()),
        }
    }

    fn test_daemon() -> ProcessParentIdentity {
        mez_mux::process::process_parent_identity_for_pid(std::process::id()).unwrap()
    }

    fn route_fixture(
        root: &Path,
        runtime_root: &Path,
        server_instance: &str,
        socket: &Path,
    ) -> (PairingRoute, String) {
        let envelope = create_launch_envelope(
            root,
            runtime_root,
            socket,
            "original-session",
            "@1",
            "%1",
            server_instance,
            11,
            22,
            33,
        )
        .unwrap();
        let token = parse_envelope(&envelope).unwrap().token;
        (
            PairingRoute::from_envelope(&parse_envelope(&envelope).unwrap()),
            token,
        )
    }

    /// Sticky selection keeps the original live server even when newer eligible
    /// servers are registered, and state resolution preserves that target.
    #[tokio::test(flavor = "current_thread")]
    async fn pairing_resolver_prefers_original_while_alive() {
        let root = temporary_root("original");
        let runtime_root = root.join("run");
        fs::create_dir_all(&runtime_root).unwrap();
        fs::set_permissions(&runtime_root, fs::Permissions::from_mode(0o700)).unwrap();
        let uid = crate::runtime::current_effective_uid();
        let digest = root_digest(&root);
        let daemon = test_daemon();
        let original_instance = server_instance_id(11, 22, "original-session", 33);
        let original_socket = runtime_root.join("original.sock");
        let (route, _token) =
            route_fixture(&root, &runtime_root, &original_instance, &original_socket);
        let original = spawn_probe_server(
            &original_socket,
            ProbeBehavior::Reply(probe_reply(
                &original_instance,
                &original_instance,
                &original_socket,
                "original-session",
                300,
                10,
                Some(1),
                &digest,
            )),
        );
        let newer_socket = runtime_root.join("newer-session.sock");
        let newer_instance = server_instance_id(99, 88, "newer-session", 44);
        let newer = spawn_probe_server(
            &newer_socket,
            ProbeBehavior::Reply(probe_reply(
                &newer_instance,
                &original_instance,
                &original_socket,
                "newer-session",
                999,
                999,
                Some(999),
                &digest,
            )),
        );
        let registry = SessionRegistry::new(runtime_root.clone(), uid);
        registry
            .upsert(registry_record(
                "newer-session",
                &runtime_root,
                999,
                Some(999),
            ))
            .unwrap();
        let PairedSelection::Target { socket, reply } =
            resolve_pairing_route(&route, &daemon, None).await
        else {
            panic!("original target unavailable");
        };
        assert_eq!(socket, original_socket);
        assert_eq!(reply.server_instance, original_instance);
        let state_path = state_file_path(&root, uid, daemon.process_id, daemon.start_token);
        let state =
            persist_pairing_selection(&route, &daemon, &state_path, None, &reply, &socket).unwrap();
        let PairedSelection::Target { socket: sticky, .. } =
            resolve_pairing_route(&route, &daemon, Some(&state)).await
        else {
            panic!("sticky target unavailable");
        };
        assert_eq!(sticky, original_socket);
        original.abort();
        newer.abort();
        let _ = fs::remove_dir_all(root);
    }

    /// Confirmed original loss selects the newest compatible live candidate by
    /// started time, registry creation, attach time and session ID ordering.
    #[tokio::test(flavor = "current_thread")]
    async fn pairing_resolver_failover_is_deterministic() {
        let root = temporary_root("failover");
        let runtime_root = root.join("run");
        fs::create_dir_all(&runtime_root).unwrap();
        fs::set_permissions(&runtime_root, fs::Permissions::from_mode(0o700)).unwrap();
        let uid = crate::runtime::current_effective_uid();
        let digest = root_digest(&root);
        let daemon = test_daemon();
        let missing_socket = runtime_root.join("original.sock");
        let original_instance = server_instance_id(11, 22, "original-session", 33);
        let (route, _token) =
            route_fixture(&root, &runtime_root, &original_instance, &missing_socket);
        let registry = SessionRegistry::new(runtime_root.clone(), uid);
        let candidates = [
            ("a", 200u64, 50u64, Some(10u64)),
            ("b", 200, 50, Some(20)),
            ("c", 200, 50, Some(20)),
            ("d", 200, 60, Some(5)),
            ("e", 300, 1, None),
        ];
        let mut tasks = Vec::new();
        let mut sockets = Vec::new();
        for (session, started, created, attach) in candidates {
            let record = registry_record(session, &runtime_root, created, attach);
            let socket = record.socket_path.clone();
            let instance = server_instance_id(500, started, session, created);
            registry.upsert(record).unwrap();
            tasks.push(spawn_probe_server(
                &socket,
                ProbeBehavior::Reply(probe_reply(
                    &instance,
                    &original_instance,
                    &missing_socket,
                    session,
                    started,
                    created,
                    attach,
                    &digest,
                )),
            ));
            sockets.push((session, socket));
        }
        let PairedSelection::Target { reply, .. } =
            resolve_pairing_route(&route, &daemon, None).await
        else {
            panic!("failover target unavailable");
        };
        assert_eq!(reply.session_id, "e");
        assert_eq!(reply.started_at_unix_seconds, 300);
        // Remove the primary winner and confirm creation/last-attach/session tie-breaks.
        registry.remove("e").unwrap();
        let PairedSelection::Target { reply, .. } =
            resolve_pairing_route(&route, &daemon, None).await
        else {
            panic!("tie-break target unavailable");
        };
        assert_eq!(reply.session_id, "d");
        registry.remove("d").unwrap();
        let PairedSelection::Target { reply, .. } =
            resolve_pairing_route(&route, &daemon, None).await
        else {
            panic!("tie-break target unavailable");
        };
        assert_eq!(reply.session_id, "b");
        for task in tasks {
            task.abort();
        }
        let _ = sockets;
        let _ = fs::remove_dir_all(root);
    }

    /// Transient original timeouts never fail over, and mismatched root digests
    /// or wrong server peer UIDs are rejected. Unconfirmed identity replacement
    /// on a reused socket is not accepted as the original server.
    #[tokio::test(flavor = "current_thread")]
    async fn pairing_resolver_rejects_transient_stale_and_incompatible_targets() {
        let root = temporary_root("reject");
        let runtime_root = root.join("run");
        fs::create_dir_all(&runtime_root).unwrap();
        fs::set_permissions(&runtime_root, fs::Permissions::from_mode(0o700)).unwrap();
        let uid = crate::runtime::current_effective_uid();
        let digest = root_digest(&root);
        let daemon = test_daemon();
        let original_socket = runtime_root.join("original.sock");
        let original_instance = server_instance_id(11, 22, "original-session", 33);
        let (route, token) =
            route_fixture(&root, &runtime_root, &original_instance, &original_socket);
        let alternate = registry_record("alternate", &runtime_root, 100, None);
        let alternate_socket = alternate.socket_path.clone();
        let alternate_server = spawn_probe_server(
            &alternate_socket,
            ProbeBehavior::Reply(probe_reply(
                &server_instance_id(77, 88, "alternate", 100),
                &original_instance,
                &original_socket,
                "alternate",
                100,
                100,
                None,
                &digest,
            )),
        );
        SessionRegistry::new(runtime_root.clone(), uid)
            .upsert(alternate)
            .unwrap();
        let transient = spawn_probe_server(&original_socket, ProbeBehavior::Stall);
        assert_eq!(
            resolve_pairing_route(&route, &daemon, None).await,
            PairedSelection::Transient
        );
        assert_eq!(
            probe_server(&original_socket, &token, uid.wrapping_add(1)).await,
            ProbeOutcome::Rejected
        );
        transient.abort();
        let _ = fs::remove_file(&original_socket);
        let mismatch = spawn_probe_server(
            &original_socket,
            ProbeBehavior::Reply(probe_reply(
                &original_instance,
                &original_instance,
                &original_socket,
                "original-session",
                1,
                1,
                None,
                &"0".repeat(64),
            )),
        );
        assert_eq!(
            resolve_pairing_route(&route, &daemon, None).await,
            PairedSelection::Rejected
        );
        mismatch.abort();
        let _ = fs::remove_file(&original_socket);
        let replacement_instance = server_instance_id(77, 88, "replacement", 99);
        let replacement = spawn_probe_server(
            &original_socket,
            ProbeBehavior::Reply(probe_reply(
                &replacement_instance,
                &original_instance,
                &original_socket,
                "original-session",
                1,
                1,
                None,
                &digest,
            )),
        );
        let PairedSelection::Target { socket, .. } =
            resolve_pairing_route(&route, &daemon, None).await
        else {
            panic!("known replacement did not permit eligible failover");
        };
        assert_eq!(socket, alternate_socket);
        replacement.abort();
        alternate_server.abort();
        let _ = fs::remove_dir_all(root);
    }

    /// Preexisting daemons without a receipt wait when no server exists, choose
    /// the newest same-root eligible server, and remain sticky across later servers.
    #[tokio::test(flavor = "current_thread")]
    async fn pairing_resolver_no_original_waits_chooses_newest_and_sticks() {
        let root = temporary_root("no-original");
        let runtime_root = root.join("run");
        fs::create_dir_all(&runtime_root).unwrap();
        fs::set_permissions(&runtime_root, fs::Permissions::from_mode(0o700)).unwrap();
        let uid = crate::runtime::current_effective_uid();
        let digest = root_digest(&root);
        let daemon = test_daemon();
        let route = PairingRoute::no_original(root.clone(), runtime_root.clone(), &daemon);
        let copilot =
            PairingRoute::copilot_no_original(root.clone(), runtime_root.clone(), &daemon);
        let state_path = state_file_path(&root, uid, daemon.process_id, daemon.start_token);
        persist_pairing_waiting(&copilot, &daemon, &state_path, None);
        let copilot_state = read_state(&state_path).unwrap().unwrap();
        assert!(state_matches_route(&copilot_state, &copilot, &daemon));
        assert!(!state_matches_route(&copilot_state, &route, &daemon));
        assert_eq!(
            resolve_pairing_route(&route, &daemon, None).await,
            PairedSelection::NoServer
        );
        let registry = SessionRegistry::new(runtime_root.clone(), uid);
        let older_socket = runtime_root.join("older.sock");
        let older_instance = server_instance_id(10, 20, "older", 1);
        let older = spawn_probe_server(
            &older_socket,
            ProbeBehavior::Reply(probe_reply(
                &older_instance,
                &older_instance,
                &older_socket,
                "older",
                100,
                10,
                Some(5),
                &digest,
            )),
        );
        registry
            .upsert(registry_record("older", &runtime_root, 10, Some(5)))
            .unwrap();
        let PairedSelection::Target { socket, reply } =
            resolve_pairing_route(&route, &daemon, None).await
        else {
            panic!("older target unavailable");
        };
        assert_eq!(socket, older_socket);
        assert_eq!(reply.server_instance, older_instance);
        let state_path = state_file_path(&root, uid, daemon.process_id, daemon.start_token);
        let state =
            persist_pairing_selection(&route, &daemon, &state_path, None, &reply, &socket).unwrap();
        let newer_socket = runtime_root.join("newer.sock");
        let newer_instance = server_instance_id(30, 40, "newer", 2);
        let newer = spawn_probe_server(
            &newer_socket,
            ProbeBehavior::Reply(probe_reply(
                &newer_instance,
                &newer_instance,
                &newer_socket,
                "newer",
                900,
                2,
                Some(2),
                &digest,
            )),
        );
        registry
            .upsert(registry_record("newer", &runtime_root, 2, Some(2)))
            .unwrap();
        let PairedSelection::Target {
            socket: first,
            reply,
        } = resolve_pairing_route(&route, &daemon, None).await
        else {
            panic!("unbound no-original target unavailable");
        };
        assert_eq!(first, newer_socket);
        assert_eq!(reply.server_instance, newer_instance);
        let PairedSelection::Target {
            socket: sticky,
            reply: sticky_reply,
        } = resolve_pairing_route(&route, &daemon, Some(&state)).await
        else {
            panic!("sticky no-original target unavailable");
        };
        assert_eq!(sticky, older_socket);
        assert_eq!(sticky_reply.server_instance, older_instance);
        older.abort();
        newer.abort();
        let _ = fs::remove_dir_all(root);
    }

    /// Spooled normalized observations are bounded, ordered and private to the
    /// daemon-keyed directory; overflow never silently overwrites accepted work.
    #[tokio::test(flavor = "current_thread")]
    async fn pairing_spool_is_bounded_ordered_and_removable() {
        let root = temporary_root("spool");
        let uid = crate::runtime::current_effective_uid();
        let daemon = test_daemon();
        let mut paths = Vec::new();
        for index in 0..MAX_SPOOL_ENTRIES {
            paths.push(
                write_spool_payload(
                    &root,
                    uid,
                    daemon.process_id,
                    daemon.start_token,
                    &serde_json::json!({"event":"postToolUse","index":index}),
                )
                .unwrap(),
            );
        }
        assert!(matches!(
            write_spool_payload(
                &root,
                uid,
                daemon.process_id,
                daemon.start_token,
                &serde_json::json!({"event":"postToolUse"}),
            ),
            Err(SpoolAppendError::Full)
        ));
        let entries =
            read_spool_payloads(&root, uid, daemon.process_id, daemon.start_token).unwrap();
        assert_eq!(entries.len(), MAX_SPOOL_ENTRIES);
        for (index, (path, payload)) in entries.iter().enumerate() {
            assert_eq!(path, &paths[index]);
            assert_eq!(payload["index"], index);
        }
        for path in paths {
            remove_spool_payload(&path).unwrap();
        }
        assert!(
            read_spool_payloads(&root, uid, daemon.process_id, daemon.start_token)
                .unwrap()
                .is_empty()
        );
        let _ = fs::remove_dir_all(root);
    }

    /// Filling the store must not evict a retired session's fence. Cleanup
    /// can reclaim all fences for a dead incarnation without touching a live one.
    #[test]
    fn cursor_session_fence_capacity_and_dead_incarnation_cleanup() {
        let root = temporary_root("cursor-fences");
        let uid = crate::runtime::current_effective_uid();
        let daemon = test_daemon();
        let _lock = try_route_lock(&root, uid, &daemon).unwrap().unwrap();
        let path = cursor_source_state_path(&root, uid, &daemon, "ended", 1).unwrap();
        let fence = serde_json::json!({"ended": true});
        write_source_state(&path, &fence).unwrap();

        let error = cursor_source_state_path(&root, uid, &daemon, "new", 1).unwrap_err();
        assert_eq!(error.kind(), crate::error::MezErrorKind::Conflict);
        assert_eq!(
            cursor_source_state_path(&root, uid, &daemon, "ended", 1).unwrap(),
            path
        );

        let stale = ProcessParentIdentity {
            start_token: daemon.start_token.saturating_add(1),
            ..daemon
        };
        let stale_path = cursor_source_state_path(&root, uid, &stale, "ended", 1).unwrap();
        write_source_state(&stale_path, &fence).unwrap();
        let stale_lock = try_route_lock(&root, uid, &stale).unwrap().unwrap();
        drop(stale_lock);
        groom_pairing_records(&root, uid, |pid, start| {
            if (pid, start) == (daemon.process_id, daemon.start_token) {
                // Inject an unreadable stat record while the process still exists.
                incarnation_is_gone_with_identity(pid, start, None)
            } else {
                incarnation_is_gone(pid, start)
            }
        });
        assert!(!stale_path.parent().unwrap().exists());
        assert_eq!(
            read_source_state::<serde_json::Value>(&path, source_state_limit()).unwrap(),
            Some(fence)
        );
        write_source_state(&stale_path, &serde_json::json!({"ended": true})).unwrap();
        groom_exited_pairing_incarnation(&root, uid, stale.process_id, stale.start_token);
        assert!(!stale_path.parent().unwrap().exists());
        assert!(path.exists());
        drop(_lock);
        fs::remove_dir_all(root).unwrap();
    }

    /// Classic Copilot stores one boot-scoped lifecycle record alongside the
    /// route state. The filename must be recognized even if the route is gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn copilot_lifecycle_grooming_preserves_the_live_incarnation() {
        let root = temporary_root("copilot-fence-grooming");
        let uid = crate::runtime::current_effective_uid();
        let daemon = test_daemon();
        let boot = crate::host::native_clock::native_boot_uuid().unwrap();
        let lifecycle_path = |birth| {
            state_directory(&root).join(format!(
                "{uid}-{}-{birth}-copilot-{boot}.json",
                daemon.process_id,
            ))
        };
        let live = lifecycle_path(daemon.start_token);
        let dead = lifecycle_path(daemon.start_token + 1);
        let state = serde_json::json!({"version": 1});
        write_source_state(&live, &state).unwrap();
        write_source_state(&dead, &state).unwrap();

        groom_dead_pairing_records(&root, uid);

        assert!(!dead.exists());
        assert_eq!(
            read_source_state(&live, source_state_limit()).unwrap(),
            Some(state)
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Two simultaneous writers must both append behind the existing head,
    /// even when its timestamp is ahead of the system clock.
    #[test]
    fn pairing_spool_serializes_concurrent_appends_after_future_head() {
        let root = temporary_root("spool-order");
        let uid = crate::runtime::current_effective_uid();
        let daemon = test_daemon();
        let directory = spool_directory(&root, uid, daemon.process_id, daemon.start_token);
        ensure_private_directory(&directory).unwrap();
        let head =
            directory.join("000900000000000000000000000000-0000000000-0000000000000000.json");
        write_private_atomic(&head, br#"{"index":0}"#).unwrap();

        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let mut writers = Vec::new();
            for index in 1..=2 {
                let root = &root;
                let barrier = &barrier;
                writers.push(scope.spawn(move || {
                    barrier.wait();
                    write_spool_payload(
                        root,
                        uid,
                        daemon.process_id,
                        daemon.start_token,
                        &serde_json::json!({"index": index}),
                    )
                    .unwrap()
                }));
            }
            let mut paths: Vec<_> = writers
                .into_iter()
                .map(|writer| writer.join().unwrap())
                .collect();
            paths.sort();
            let entries =
                read_spool_payloads(&root, uid, daemon.process_id, daemon.start_token).unwrap();
            assert_eq!(entries.len(), 3);
            assert_eq!(entries[0].0, head);
            assert_eq!([&entries[1].0, &entries[2].0], [&paths[0], &paths[1]]);
            let prefix = |path: &Path| {
                path.file_name().unwrap().to_str().unwrap()[..30]
                    .parse::<u128>()
                    .unwrap()
            };
            assert_eq!(prefix(&paths[0]), prefix(&head) + 1);
            assert_eq!(prefix(&paths[1]), prefix(&head) + 2);
        });
        fs::remove_dir_all(root).unwrap();
    }
}
