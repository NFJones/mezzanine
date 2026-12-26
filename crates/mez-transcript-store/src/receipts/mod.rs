//! Durable append receipts for a transcript worker's uncertain commit window.
//!
//! Receipts retain canonical encoded rows independently of the archive. All
//! admission and retirement changes share the conversation's append lock; a
//! receipt is acknowledged only after its file and parent directory are synced.
//! Canonical filenames route scans to exact locked conversations before any
//! file is opened; routing never substitutes for full content validation.
//! Unknown names fail closed, while another conversation's recognized receipt
//! is checked by its own owner or global recovery, not unrelated admission.
//! Global recovery discovers identities, then re-enumerates under each exact
//! lock so a receipt retired before ownership acquisition is benign. Its
//! v1 row receipts and v2 initial-projection receipts share routing and ownership.
//! Projection admission publishes all replay authority before acknowledgment,
//! including a genuine empty archive. Digests cover the complete v2 payload.
//! The accumulated snapshot is preflighted in full before any archive is changed;
//! new conversations discovered by a later scan remain for the next recovery.
//! Typed initial v7 receipts bind independent raw rows, accounting and one exact
//! planned root with its backing. Their original owner repairs interrupted
//! publication before normal cold replay; missing required authority refuses
//! the affected conversation rather than selecting partial raw-only history.
//! Selective initial admission is retired, while original journals keep their
//! codec and ownership. Recovery may settle an already complete historical
//! promise; incomplete incompatible projection stays retained without replay.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
};
use std::path::{Path, PathBuf};

use mez_agent::transcript::{TranscriptEntry, validate_conversation_id};
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, chmodat, fstat, mkdirat, openat,
    renameat_with, statat, unlinkat,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Result, TranscriptStoreError, TranscriptStoreErrorKind};

use super::TranscriptAppendBatch;
use super::custody::CustodyAppendPlan;
use super::custody::CustodyReceiptKind;
use super::encoding::{decode_transcript_entry, encode_transcript_entry};
use super::types::{AgentCompactionEpoch, AgentTranscriptStore};

pub(super) mod custody;
/// Initial projection publication and whole-payload recovery checks.
mod initial_projection;
/// Ordinary occurrence publication follows the exact original append proposal.
mod ordinary_accounting;
mod startup;
pub use custody::CustodyAppendReceipt;

const RECEIPT_VERSION: u64 = 1;
/// Projection-bearing receipts retain a complete initial replay source.
const PROJECTION_RECEIPT_VERSION: u64 = 2;
/// Original native input remains owned until the MMP canonical journal commits.
const NATIVE_RECEIPT_VERSION: u64 = 3;
/// Original sender handoff uses a separate source role and receipt namespace.
const HANDOFF_RECEIPT_VERSION: u64 = 4;
/// Complete inherited raw placement/costs with optional initial summary authority.
const ACCOUNTED_INITIAL_RECEIPT_VERSION: u64 = 5;
/// Ordinary producer identities survive pending cancellation, retries and commit.
const ACCOUNTED_APPEND_RECEIPT_VERSION: u64 = 6;
/// Typed root and independent raw placement share one original initial owner.
const TYPED_INITIAL_RECEIPT_VERSION: u64 = 7;

/// One-shot test handshake after receipt path enumeration, before opening files.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub(super) struct ReceiptEnumerationBarrier {
    /// If set, only an inventory for this exact conversation consumes the gate.
    conversation_id: Option<String>,
    /// Reports that the path snapshot has been captured.
    observed: std::sync::mpsc::Sender<()>,
    /// Releases the scan after a competing conversation finishes settlement.
    resume: std::sync::mpsc::Receiver<()>,
}

/// Versioned exact payload and generation retained until durable settlement.
#[derive(Serialize, Deserialize)]
pub(super) struct AppendReceipt {
    version: u64,
    conversation_id: String,
    first_sequence: u64,
    generation: u64,
    digest: String,
    rows: Vec<String>,
    /// Version-two initial authority; forbidden on a version-one receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction_epoch: Option<AgentCompactionEpoch>,
    /// Original raw accounting is valid only in an explicit version-five owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initial_row_accounting: Option<super::InitialTranscriptRowAccounting>,
    /// Version-six ordinary proposal; never initial or native replay authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    row_accounting: Option<super::TranscriptAppendAccounting>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initial_replay_epoch: Option<super::replay_epoch::InitialReplayEpoch>,
    /// Original physical batch and source; never decoded as ACK authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_input: Option<CustodyAppendPlan>,
    /// Original sender terminal fact; cannot be decoded as native peer input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal_handoff: Option<CustodyAppendPlan>,
}

impl AppendReceipt {
    /// Bind the physical write to the original generation and accounting,
    /// not just its visible TSV rows or its queue position.
    fn suffix_owner(&self) -> String {
        format!("{}:{}", self.filename(), self.digest)
    }

    /// Encodes every owned domain into one versioned receipt identity.
    fn from_batch(batch: &TranscriptAppendBatch, generation: u64) -> Result<Self> {
        if generation == 0 {
            return Err(TranscriptStoreError::invalid_args(
                "transcript receipt requires a nonzero generation",
            ));
        }
        let rows = batch
            .entries()
            .iter()
            .map(encode_transcript_entry)
            .collect::<Result<Vec<_>>>()?;
        let compaction_epoch = batch.initial_compaction_epoch().cloned();
        let initial_row_accounting = batch.initial_row_accounting().cloned();
        let row_accounting = batch.row_accounting().cloned();
        let initial_replay_epoch = batch.initial_replay_epoch().cloned();
        if initial_replay_epoch.is_some() && initial_row_accounting.is_none() {
            return Err(TranscriptStoreError::invalid_args(
                "initial typed root requires complete raw accounting",
            ));
        }
        let version = if initial_replay_epoch.is_some() {
            TYPED_INITIAL_RECEIPT_VERSION
        } else if row_accounting.is_some() {
            ACCOUNTED_APPEND_RECEIPT_VERSION
        } else if initial_row_accounting.is_some() {
            ACCOUNTED_INITIAL_RECEIPT_VERSION
        } else if compaction_epoch.is_some() {
            PROJECTION_RECEIPT_VERSION
        } else {
            RECEIPT_VERSION
        };
        let digest = digest_payload(
            &rows,
            compaction_epoch.as_ref(),
            None,
            initial_row_accounting.as_ref(),
            row_accounting.as_ref(),
            initial_replay_epoch.as_ref(),
        )?;
        Ok(Self {
            version,
            conversation_id: batch.conversation_id().into(),
            first_sequence: batch.first_sequence(),
            generation,
            digest,
            rows,
            compaction_epoch,
            initial_row_accounting,
            row_accounting,
            initial_replay_epoch,
            native_input: None,
            terminal_handoff: None,
        })
    }

    /// Reconstructs and validates the complete payload before trusting its rows.
    fn batch(&self) -> Result<TranscriptAppendBatch> {
        if self.generation == 0
            || !matches!(
                self.version,
                RECEIPT_VERSION
                    | PROJECTION_RECEIPT_VERSION
                    | NATIVE_RECEIPT_VERSION
                    | HANDOFF_RECEIPT_VERSION
                    | ACCOUNTED_INITIAL_RECEIPT_VERSION
                    | ACCOUNTED_APPEND_RECEIPT_VERSION
                    | TYPED_INITIAL_RECEIPT_VERSION
            )
            || (self.version != TYPED_INITIAL_RECEIPT_VERSION
                && self.initial_replay_epoch.is_some())
            || (self.version == TYPED_INITIAL_RECEIPT_VERSION
                && (self.initial_replay_epoch.is_none()
                    || self.initial_row_accounting.is_none()
                    || self.compaction_epoch.is_some()
                    || self.row_accounting.is_some()
                    || self.custody_plan().is_some()))
            || (self.version != ACCOUNTED_APPEND_RECEIPT_VERSION && self.row_accounting.is_some())
            || (self.version == ACCOUNTED_APPEND_RECEIPT_VERSION
                && (self.row_accounting.is_none()
                    || self.initial_row_accounting.is_some()
                    || self.compaction_epoch.is_some()
                    || self.custody_plan().is_some()))
            || (!matches!(
                self.version,
                ACCOUNTED_INITIAL_RECEIPT_VERSION | TYPED_INITIAL_RECEIPT_VERSION
            ) && self.initial_row_accounting.is_some())
            || (self.version == ACCOUNTED_INITIAL_RECEIPT_VERSION
                && (self.initial_row_accounting.is_none() || self.custody_plan().is_some()))
            || (self.version == RECEIPT_VERSION
                && (self.compaction_epoch.is_some() || self.custody_plan().is_some()))
            || (self.version == PROJECTION_RECEIPT_VERSION
                && (self.compaction_epoch.is_none() || self.custody_plan().is_some()))
            || (self.version == NATIVE_RECEIPT_VERSION
                && (self.compaction_epoch.is_some()
                    || self.terminal_handoff.is_some()
                    || self
                        .native_input
                        .as_ref()
                        .is_none_or(|p| p.source().kind() != CustodyReceiptKind::NativeInput)))
            || (self.version == HANDOFF_RECEIPT_VERSION
                && (self.compaction_epoch.is_some()
                    || self.native_input.is_some()
                    || self
                        .terminal_handoff
                        .as_ref()
                        .is_none_or(|p| p.source().kind() != CustodyReceiptKind::TerminalHandoff)))
            || self.digest
                != digest_payload(
                    &self.rows,
                    self.compaction_epoch.as_ref(),
                    self.custody_plan(),
                    self.initial_row_accounting.as_ref(),
                    self.row_accounting.as_ref(),
                    self.initial_replay_epoch.as_ref(),
                )?
        {
            return Err(TranscriptStoreError::invalid_state(
                "transcript receipt identity is invalid",
            ));
        }
        let entries = self
            .rows
            .iter()
            .map(|row| decode_transcript_entry(row))
            .collect::<Result<Vec<_>>>()?;
        if let Some(native) = self.custody_plan() {
            native.validate_rows(&entries)?;
            if self.generation != native.source().message_sequence() {
                return Err(TranscriptStoreError::invalid_state(
                    "native transcript receipt generation changed",
                ));
            }
        }
        let mut batch = if let Some(initial) = &self.initial_replay_epoch {
            TranscriptAppendBatch::initial_replay(initial.clone(), entries)?
        } else {
            match self.compaction_epoch.as_ref() {
                Some(epoch) => TranscriptAppendBatch::initial_projection(epoch.clone(), entries)?,
                None => TranscriptAppendBatch::rows(entries)?,
            }
        };
        if let Some(accounting) = &self.initial_row_accounting {
            batch = batch.with_initial_row_accounting(accounting.clone())?;
        }
        if let Some(accounting) = &self.row_accounting {
            batch = batch.with_row_accounting(accounting.clone())?;
        }
        if batch.conversation_id() != self.conversation_id
            || batch.first_sequence() != self.first_sequence
        {
            return Err(TranscriptStoreError::invalid_state(
                "transcript receipt rows do not match identity",
            ));
        }
        Ok(batch)
    }

    /// Validates projection ownership too, even when a caller needs only rows.
    fn entries(&self) -> Result<Vec<TranscriptEntry>> {
        Ok(self.batch()?.entries().to_vec())
    }

    /// Routes metadata-only ownership without relaxing numeric row identities.
    fn filename(&self) -> String {
        if let Some(native) = self.custody_plan() {
            return custody::filename(
                &self.conversation_id,
                native.source().kind(),
                &native.source().occurrence(),
            );
        }
        if matches!(
            self.version,
            PROJECTION_RECEIPT_VERSION
                | ACCOUNTED_INITIAL_RECEIPT_VERSION
                | TYPED_INITIAL_RECEIPT_VERSION
        ) && self.first_sequence == 0
        {
            return format!(
                "{}-initial-{:020}.json",
                self.conversation_id, self.generation
            );
        }
        format!(
            "{}-{:020}-{:020}.json",
            self.conversation_id, self.first_sequence, self.generation
        )
    }

    /// Borrows physical data only after version/kind validation at admission.
    fn custody_plan(&self) -> Option<&CustodyAppendPlan> {
        self.native_input
            .as_ref()
            .or(self.terminal_handoff.as_ref())
    }

    /// Identifies complete initial owners independently of physical row count.
    fn has_initial_authority(&self) -> bool {
        self.compaction_epoch.is_some()
            || self.initial_row_accounting.is_some()
            || self.initial_replay_epoch.is_some()
    }
}

fn digest_rows(rows: &[String]) -> String {
    let mut digest = Sha256::new();
    for row in rows {
        digest.update((row.len() as u64).to_be_bytes());
        digest.update(row.as_bytes());
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Preserves the v1 digest while binding v2 rows and complete epoch bytes to a
/// separate domain. Empty metadata-only payloads still have full CID authority.
fn digest_payload(
    rows: &[String],
    epoch: Option<&AgentCompactionEpoch>,
    native: Option<&CustodyAppendPlan>,
    accounting: Option<&super::InitialTranscriptRowAccounting>,
    append_accounting: Option<&super::TranscriptAppendAccounting>,
    initial_replay: Option<&super::replay_epoch::InitialReplayEpoch>,
) -> Result<String> {
    if let Some(initial) = initial_replay {
        let mut digest = Sha256::new();
        digest.update(b"mezzanine-initial-typed-replay-v7\0");
        digest.update(digest_rows(rows).as_bytes());
        for encoded in [serde_json::to_vec(initial), serde_json::to_vec(&accounting)] {
            let encoded = encoded.map_err(|_| {
                TranscriptStoreError::invalid_state("initial typed receipt encode failed")
            })?;
            digest.update((encoded.len() as u64).to_be_bytes());
            digest.update(encoded);
        }
        return Ok(digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect());
    }
    if let Some(accounting) = append_accounting {
        let encoded = serde_json::to_vec(accounting).map_err(|_| {
            TranscriptStoreError::invalid_state("ordinary append accounting encode failed")
        })?;
        let mut digest = Sha256::new();
        digest.update(b"mezzanine-transcript-append-accounting-v6\0");
        digest.update(digest_rows(rows).as_bytes());
        digest.update((encoded.len() as u64).to_be_bytes());
        digest.update(encoded);
        return Ok(digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect());
    }
    if let Some(accounting) = accounting {
        let mut digest = Sha256::new();
        digest.update(b"mezzanine-initial-transcript-accounting-v5\0");
        digest.update(digest_rows(rows).as_bytes());
        for encoded in [serde_json::to_vec(&epoch), serde_json::to_vec(accounting)] {
            let encoded = encoded.map_err(|_| {
                TranscriptStoreError::invalid_state(
                    "initial transcript receipt accounting encode failed",
                )
            })?;
            digest.update((encoded.len() as u64).to_be_bytes());
            digest.update(encoded);
        }
        return Ok(digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect());
    }
    if let Some(native) = native {
        let metadata = serde_json::to_vec(native).map_err(|_| {
            TranscriptStoreError::invalid_state("native transcript receipt metadata encode failed")
        })?;
        let mut digest = Sha256::new();
        digest.update(match native.source().kind() {
            CustodyReceiptKind::NativeInput => {
                b"mezzanine-native-transcript-append-v3\0".as_slice()
            }
            CustodyReceiptKind::TerminalHandoff => {
                b"mezzanine-terminal-transcript-append-v4\0".as_slice()
            }
        });
        digest.update(digest_rows(rows).as_bytes());
        digest.update((metadata.len() as u64).to_le_bytes());
        digest.update(metadata);
        return Ok(digest
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect());
    }
    let Some(epoch) = epoch else {
        return Ok(digest_rows(rows));
    };
    let encoded = serde_json::to_vec(epoch).map_err(|error| {
        TranscriptStoreError::invalid_state(format!(
            "transcript receipt projection encode failed: {error}"
        ))
    })?;
    let mut digest = Sha256::new();
    digest.update(b"mezzanine-initial-transcript-projection-v2\0");
    digest.update(digest_rows(rows).as_bytes());
    digest.update((encoded.len() as u64).to_be_bytes());
    digest.update(encoded);
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Parses canonical filename routing identity without opening or trusting rows.
/// Staging files are not accepted receipts; unknown names fail closed even in a
/// scoped scan because they cannot safely be assigned to another lock owner.
fn receipt_conversation_id(path: &Path) -> Result<Option<&str>> {
    let invalid = || TranscriptStoreError::invalid_state("transcript receipt filename is invalid");
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?;
    let staging = name.ends_with(".json.tmp");
    let name = if staging {
        &name[..name.len() - 4]
    } else {
        name
    };
    let stem = name.strip_suffix(".json").ok_or_else(invalid)?;
    if let Some((conversation, digest)) =
        ["-native-", "-handoff-"].into_iter().find_map(|separator| {
            stem.rsplit_once(separator).filter(|(_, hash)| {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        })
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        validate_conversation_id(conversation)?;
        return Ok((!staging).then_some(conversation));
    }
    let (prefix, generation) = stem.rsplit_once('-').ok_or_else(invalid)?;
    let (conversation_id, sequence) = prefix.rsplit_once('-').ok_or_else(invalid)?;
    validate_conversation_id(conversation_id)?;
    // Metadata-only ownership has its own explicit namespace. Numeric zero
    // remains noncanonical, so legacy unknown-name fences are not weakened.
    let numbers = if sequence == "initial" {
        vec![generation]
    } else {
        vec![sequence, generation]
    };
    for number in numbers {
        if number.len() != 20
            || !number.bytes().all(|byte| byte.is_ascii_digit())
            || number.parse::<u64>().ok().is_none_or(|value| value == 0)
        {
            return Err(invalid());
        }
    }
    Ok((!staging).then_some(conversation_id))
}

/// Checks that the configured receipt name still selects the open directory.
/// The descriptor binds I/O, but this check is not a namespace lease.
fn check_receipt_directory_selection(path: &Path, directory: &fs::File) -> Result<()> {
    let changed =
        || TranscriptStoreError::conflict("transcript receipt directory selection changed");
    let selected = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
        Err(error) => return Err(error.into()),
    };
    let opened = directory.metadata()?;
    if !selected.is_dir() || (selected.dev(), selected.ino()) != (opened.dev(), opened.ino()) {
        return Err(changed());
    }
    Ok(())
}

/// Opens the selected receipt without following a leaf symlink. When the
/// caller owns an inventory descriptor, both observations use that directory.
fn open_selected_receipt(path: &Path, directory: Option<&fs::File>) -> Result<fs::File> {
    let not_regular =
        || TranscriptStoreError::invalid_state("transcript receipt is not a regular file");
    let file = if let Some(directory) = directory {
        let name = path.file_name().ok_or_else(not_regular)?;
        let selected =
            statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
        if FileType::from_raw_mode(selected.st_mode) != FileType::RegularFile {
            return Err(not_regular());
        }
        let file = fs::File::from(
            openat(
                directory,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(std::io::Error::from)?,
        );
        let opened = fstat(&file).map_err(std::io::Error::from)?;
        if (opened.st_dev, opened.st_ino) != (selected.st_dev, selected.st_ino) {
            return Err(TranscriptStoreError::conflict(
                "selected transcript receipt changed during open",
            ));
        }
        file
    } else {
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(not_regular());
        }
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?
    };
    if !file.metadata()?.is_file() {
        return Err(not_regular());
    }
    Ok(file)
}

/// Live receipt ownership under the caller's conversation lock. Keeping the
/// file open prevents inode reuse; it does not make name checks and unlink
/// atomic against out-of-band changes.
pub(super) struct AdmittedAppendReceipt {
    root: fs::File,
    directory: fs::File,
    file: fs::File,
    extension: Option<crate::store::ValidatedRawExtension>,
}

/// Physical selection of an exact ordinary receipt across worker phases.
/// This is not a held mutation lock, proof of RAW durability, or permission
/// to recreate a missing journal. A live writer must requalify all names.
#[derive(Debug, Clone)]
pub struct OrdinaryReceiptSelection {
    admitted: std::sync::Arc<OrdinaryReceiptFiles>,
}

#[derive(Debug)]
struct OrdinaryReceiptFiles {
    root: fs::File,
    directory: fs::File,
    file: fs::File,
    receipt_name: String,
    receipt_digest: String,
    // Set only after the joined store operation has synced receipt retirement.
    settled: std::sync::atomic::AtomicBool,
}

impl AgentTranscriptStore {
    fn append_receipt_directory(&self) -> PathBuf {
        self.root.join(".append-receipts")
    }

    /// Opens an existing receipt directory or publishes a fully prepared one.
    /// The single staging name contains no receipt data. A concurrent publisher
    /// can finish preparing it, and a crash need not leave a new name per retry.
    fn provision_append_receipt_directory(&self, root: &fs::File) -> Result<fs::File> {
        use rustix::io::Errno;

        const LIVE: &str = ".append-receipts";
        const STAGING: &str = ".append-receipts.provisioning";
        let open = |name| {
            openat(
                root,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
        };
        let io = |error| TranscriptStoreError::from(std::io::Error::from(error));
        let invalid = || {
            TranscriptStoreError::invalid_state(
                "transcript receipt directory is not a real directory",
            )
        };
        let open_live = || match open(LIVE) {
            Ok(file) => Ok(fs::File::from(file)),
            Err(Errno::LOOP | Errno::NOTDIR) => Err(invalid()),
            Err(error) => Err(io(error)),
        };
        let directory = match open_live() {
            Ok(directory) => directory,
            Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => {
                match mkdirat(root, STAGING, Mode::from_raw_mode(0o700)) {
                    Ok(()) => {
                        #[cfg(test)]
                        {
                            let barrier = self
                                .receipt_directory_creation_barrier
                                .lock()
                                .unwrap()
                                .take();
                            if let Some(barrier) = barrier {
                                barrier.observed.send(()).unwrap();
                                barrier
                                    .resume
                                    .recv_timeout(std::time::Duration::from_secs(10))
                                    .unwrap();
                            }
                        }
                    }
                    Err(Errno::EXIST) => {}
                    Err(error) => return Err(io(error)),
                }
                let prepare = || -> Result<fs::File> {
                    // The initial open may have missed a concurrent publication.
                    // Recheck before attempting to recover the staging name.
                    match open_live() {
                        Ok(directory) => return Ok(directory),
                        Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => {}
                        Err(error) => return Err(error),
                    }
                    let named = statat(root, STAGING, AtFlags::SYMLINK_NOFOLLOW).map_err(io)?;
                    if FileType::from_raw_mode(named.st_mode) != FileType::Directory
                        || named.st_uid != rustix::process::geteuid().as_raw()
                        || named.st_mode & 0o077 != 0
                    {
                        return Err(invalid());
                    }
                    // As with initial directory creation elsewhere in this private
                    // store, a restrictive umask may require mode repair before an
                    // ordinary open. This check is not a lease against external edits.
                    if named.st_mode & 0o700 != 0o700 {
                        chmodat(root, STAGING, Mode::from_raw_mode(0o700), AtFlags::empty())
                            .map_err(io)?;
                    }
                    let staged = fs::File::from(open(STAGING).map_err(io)?);
                    let check_staged = || -> Result<()> {
                        let current =
                            statat(root, STAGING, AtFlags::SYMLINK_NOFOLLOW).map_err(io)?;
                        if FileType::from_raw_mode(current.st_mode) != FileType::Directory
                            || (current.st_dev, current.st_ino) != (named.st_dev, named.st_ino)
                        {
                            return Err(invalid());
                        }
                        Ok(())
                    };
                    let opened = fstat(&staged).map_err(io)?;
                    if (opened.st_dev, opened.st_ino) != (named.st_dev, named.st_ino)
                        || opened.st_uid != named.st_uid
                        || opened.st_mode & 0o777 != 0o700
                    {
                        return Err(invalid());
                    }
                    for entry in Dir::read_from(&staged).map_err(io)? {
                        let entry = entry.map_err(io)?;
                        if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
                            // A sibling may already be publishing receipts through this
                            // descriptor; recognize that only if the staging name moved.
                            check_staged()?;
                            return Err(invalid());
                        }
                    }
                    check_staged()?;
                    renameat_with(root, STAGING, root, LIVE, RenameFlags::NOREPLACE).map_err(io)?;
                    Ok(staged)
                };
                match prepare() {
                    Ok(staged) => staged,
                    Err(error)
                        if matches!(
                            error.io_kind(),
                            Some(std::io::ErrorKind::NotFound | std::io::ErrorKind::AlreadyExists)
                        ) =>
                    {
                        open_live()?
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        check_receipt_directory_selection(&self.append_receipt_directory(), &directory)?;
        Ok(directory)
    }

    /// Recheck the exact names relative to the selected inventory after the
    /// RAW scan. An occupied leaf (even if unreadable), changed directory or
    /// uncertain stat cannot prove absence. No receipt is opened or changed.
    fn observe_overlap_receipt_artifacts_absent(
        &self,
        directory: Option<&fs::File>,
        published: &str,
        staging: &str,
    ) -> bool {
        let path = self.append_receipt_directory();
        let Some(directory) = directory else {
            return fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
        };
        check_receipt_directory_selection(&path, directory).is_ok()
            && [published, staging].into_iter().all(|name| {
                matches!(
                    statat(directory, name, AtFlags::SYMLINK_NOFOLLOW),
                    Err(rustix::io::Errno::NOENT)
                )
            })
            && check_receipt_directory_selection(&path, directory).is_ok()
    }

    /// Enumerates paths only, without claiming any conversation's receipt content.
    fn append_receipt_paths(&self) -> Result<Vec<PathBuf>> {
        self.append_receipt_inventory(None, None)
            .map(|(_, paths)| paths)
    }

    /// Captures names under an open directory, without opening unrelated files.
    /// Live admission resolves the directory relative to its retained root.
    fn append_receipt_inventory(
        &self,
        _conversation_id: Option<&str>,
        root: Option<&fs::File>,
    ) -> Result<(Option<fs::File>, Vec<PathBuf>)> {
        let path = self.append_receipt_directory();
        let opened = if let Some(root) = root {
            openat(
                root,
                ".append-receipts",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map(fs::File::from)
            .map_err(std::io::Error::from)
        } else {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&path)
        };
        let directory = match opened {
            Ok(directory) => directory,
            Err(error) if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript receipt directory is not a real directory",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((None, Vec::new()));
            }
            Err(error) => return Err(error.into()),
        };
        let mut paths = Vec::new();
        for entry in Dir::read_from(&directory).map_err(std::io::Error::from)? {
            let entry = entry.map_err(std::io::Error::from)?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                paths.push(path.join(OsStr::from_bytes(name)));
            }
        }
        paths.sort();
        #[cfg(any(test, feature = "test-support"))]
        self.wait_at_receipt_enumeration_barrier(_conversation_id)?;
        check_receipt_directory_selection(&path, &directory)?;
        Ok((Some(directory), paths))
    }

    /// Reads only identities whose exact append locks the caller already owns.
    /// Cooperative admission/settlement cannot remove a selected path while its
    /// lock is held, so every selected stat/read error remains a hard failure.
    fn read_locked_append_receipts(
        &self,
        conversation_ids: &[&str],
    ) -> Result<Vec<(PathBuf, AppendReceipt, Vec<TranscriptEntry>)>> {
        self.read_locked_append_receipts_at(conversation_ids, self.append_receipt_paths()?)
    }

    /// Reads the same captured inventory used for native staging admission.
    /// Re-enumeration must not hide a selected path lost under its owner's lock.
    fn read_locked_append_receipts_at(
        &self,
        conversation_ids: &[&str],
        paths: Vec<PathBuf>,
    ) -> Result<Vec<(PathBuf, AppendReceipt, Vec<TranscriptEntry>)>> {
        self.read_selected_append_receipts(conversation_ids, paths, None)
    }

    fn read_selected_append_receipts(
        &self,
        conversation_ids: &[&str],
        paths: Vec<PathBuf>,
        directory: Option<&fs::File>,
    ) -> Result<Vec<(PathBuf, AppendReceipt, Vec<TranscriptEntry>)>> {
        paths
            .into_iter()
            .filter_map(|path| match receipt_conversation_id(&path) {
                Ok(Some(id)) if conversation_ids.contains(&id) => Some(Ok(path)),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .map(|path| {
                let path = path?;
                let mut file = open_selected_receipt(&path, directory)?;
                let receipt: AppendReceipt = if custody::is_custody_filename(&path) {
                    custody::read_data(&file)?
                } else {
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes)?;
                    serde_json::from_slice(&bytes).map_err(|error| {
                        TranscriptStoreError::invalid_state(format!(
                            "transcript receipt decode failed: {error}"
                        ))
                    })?
                };
                validate_conversation_id(&receipt.conversation_id)?;
                if path
                    .file_name()
                    .is_none_or(|name| name != receipt.filename().as_str())
                {
                    return Err(TranscriptStoreError::invalid_state(
                        "transcript receipt filename does not match identity",
                    ));
                }
                let entries = receipt.entries()?;
                Ok((path, receipt, entries))
            })
            .collect()
    }

    /// Captures a rolling recovery snapshot under each exact conversation lock.
    /// Initial names provide lock routing only. Fresh enumeration after locking
    /// omits benign prior retirement without ignoring errors on selected paths.
    /// Locks are released here before recovery calls the locking append API.
    fn read_append_receipts(&self) -> Result<Vec<(PathBuf, AppendReceipt, Vec<TranscriptEntry>)>> {
        let mut conversation_ids = std::collections::BTreeSet::new();
        for path in self.append_receipt_paths()? {
            if let Some(id) = receipt_conversation_id(&path)? {
                conversation_ids.insert(id.to_owned());
            }
        }
        let mut receipts = Vec::new();
        for id in conversation_ids {
            let _lock = self.acquire_conversation_lock(&id)?;
            receipts.extend(self.read_locked_append_receipts(&[&id])?);
        }
        Ok(receipts)
    }

    /// Gates one receipt scan on this handle or its clones, without global state.
    #[cfg(any(test, feature = "test-support"))]
    pub fn gate_next_receipt_enumeration_for_tests(
        &self,
        observed: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        self.install_receipt_enumeration_gate(None, observed, resume);
    }

    /// Gates only a receipt inventory captured for this conversation. Store-wide
    /// observers and other conversations cannot consume the one-shot handshake.
    #[cfg(any(test, feature = "test-support"))]
    pub fn gate_conversation_receipt_enumeration_for_tests(
        &self,
        conversation_id: &str,
        observed: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        self.install_receipt_enumeration_gate(Some(conversation_id.to_owned()), observed, resume);
    }

    #[cfg(any(test, feature = "test-support"))]
    fn install_receipt_enumeration_gate(
        &self,
        conversation_id: Option<String>,
        observed: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self.receipt_enumeration_barrier.lock().unwrap() = Some(ReceiptEnumerationBarrier {
            conversation_id,
            observed,
            resume,
        });
    }

    /// Consumes the per-store handshake without retaining its mutex while paused.
    #[cfg(any(test, feature = "test-support"))]
    fn wait_at_receipt_enumeration_barrier(&self, conversation_id: Option<&str>) -> Result<()> {
        let barrier = {
            let mut slot = self.receipt_enumeration_barrier.lock().map_err(|_| {
                TranscriptStoreError::invalid_state("receipt enumeration test barrier poisoned")
            })?;
            if slot.as_ref().is_some_and(|barrier| {
                barrier.conversation_id.is_none()
                    || barrier.conversation_id.as_deref() == conversation_id
            }) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(barrier) = barrier {
            barrier.observed.send(()).map_err(|_| {
                TranscriptStoreError::invalid_state(
                    "receipt enumeration test observer disconnected",
                )
            })?;
            barrier
                .resume
                .recv_timeout(std::time::Duration::from_secs(10))
                .map_err(|error| {
                    TranscriptStoreError::invalid_state(format!(
                        "receipt enumeration test barrier failed: {error}"
                    ))
                })?;
        }
        Ok(())
    }

    /// Refuses a saved fork while either locked identity has retained receipt
    /// ownership. This is only an admission fence: the existing persistence
    /// owner must settle accepted rows, and no receipt is replayed or retired.
    pub(super) fn ensure_fork_receipts_settled(&self, source: &str, target: &str) -> Result<()> {
        let paths = self.append_receipt_paths()?;
        if self.has_custody_staging_paths(source, None, &paths)?
            || self.has_custody_staging_paths(target, None, &paths)?
        {
            return Err(TranscriptStoreError::conflict(
                "saved fork requires native staging to settle",
            ));
        }
        for (_, receipt, _) in self.read_locked_append_receipts_at(&[source, target], paths)? {
            if receipt.conversation_id == source || receipt.conversation_id == target {
                return Err(TranscriptStoreError::conflict(
                    "saved fork requires source and target append receipts to settle",
                ));
            }
        }
        Ok(())
    }

    /// Checks only recovery owners overlapping a physical source prefix. The
    /// caller holds this exact conversation's append lease; later-only receipt
    /// ownership cannot block verification of an earlier original source.
    /// Undecoded native staging conservatively fences every prefix.
    pub(super) fn prefix_has_pending_append_receipts(
        &self,
        conversation_id: &str,
        through: u64,
        _lease: &fs::File,
    ) -> Result<bool> {
        let paths = self.append_receipt_paths()?;
        if self.has_custody_staging_paths(conversation_id, None, &paths)? {
            return Ok(true);
        }
        Ok(self
            .read_locked_append_receipts_at(&[conversation_id], paths)?
            .iter()
            .any(|(_, receipt, rows)| {
                receipt.conversation_id == conversation_id
                    && (rows.first().is_some_and(|row| row.sequence <= through)
                        || (rows.is_empty() && receipt.has_initial_authority()))
            }))
    }

    /// Ordinary producers cannot fill the native row's reserved position or
    /// publish a later suffix before original-root c1 settlement. Only the
    /// native worker's private lease methods may complete that canonical owner.
    /// Every caller already holds the conversation's actual mutation lock.
    pub(super) fn ensure_custody_receipts_settled_locked(
        &self,
        conversation_id: &str,
    ) -> Result<()> {
        let (directory, paths) = self.append_receipt_inventory(Some(conversation_id), None)?;
        self.read_append_admission_receipts_locked(conversation_id, directory.as_ref(), paths)
            .map(|_| ())
    }

    /// Qualifies native custody and ordinary pending receipts from one inventory
    /// while the caller owns this conversation's mutation lease.
    fn read_append_admission_receipts_locked(
        &self,
        conversation_id: &str,
        directory: Option<&fs::File>,
        paths: Vec<PathBuf>,
    ) -> Result<Vec<(PathBuf, AppendReceipt, Vec<TranscriptEntry>)>> {
        let unsettled = || {
            TranscriptStoreError::conflict("canonical native input append remains unsettled")
                .mark_local_transcript_precommit_retryable()
        };
        if self.has_custody_staging_in_inventory(conversation_id, None, &paths, directory)? {
            return Err(unsettled());
        }
        let pending = self.read_selected_append_receipts(&[conversation_id], paths, directory)?;
        if let Some(directory) = directory {
            check_receipt_directory_selection(&self.append_receipt_directory(), directory)?;
        }
        if pending
            .iter()
            .any(|(_, receipt, _)| receipt.custody_plan().is_some())
        {
            return Err(unsettled());
        }
        Ok(pending)
    }

    /// Reports retained append ownership under the exact conversation lease.
    /// Failed child setup uses this fence before removing files: an accepted or
    /// uncertain payload must remain available for checked recovery. Invalid
    /// routing or damaged selected receipts are errors, never proof of absence.
    pub fn has_unsettled_append_receipts(&self, conversation_id: &str) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        let _lease = self.acquire_conversation_lock(conversation_id)?;
        self.has_unsettled_append_receipts_locked(conversation_id, &_lease)
    }

    /// Conversion freezes the presence or absence of each original image.
    /// Do not freeze a legacy row while another retained producer may still
    /// publish its accounting. The caller owns this conversation's lease.
    pub(crate) fn conversion_has_pending_owner(
        &self,
        cid: &str,
        owner: &str,
        through: u64,
    ) -> Result<bool> {
        Ok(self
            .read_locked_append_receipts(&[cid])?
            .iter()
            .any(|(_, receipt, _)| {
                (receipt.row_accounting.is_some() || receipt.initial_row_accounting.is_some())
                    && receipt.first_sequence <= through
                    && receipt.suffix_owner() != owner
            }))
    }

    /// Checks append ownership while the caller retains the ordinary mutation
    /// lease. Native custody spans its preparation and canonical commit journals
    /// under that same lease and must not recursively acquire it.
    pub(super) fn has_unsettled_append_receipts_locked(
        &self,
        conversation_id: &str,
        _lease: &fs::File,
    ) -> Result<bool> {
        let paths = self.append_receipt_paths()?;
        Ok(
            self.has_custody_staging_paths(conversation_id, None, &paths)?
                || !self
                    .read_locked_append_receipts_at(&[conversation_id], paths)?
                    .is_empty(),
        )
    }

    /// Allows an original native worker to own its exact canonical receipt
    /// under the same mutation lease; every other recovery owner still fences it.
    pub(super) fn has_foreign_custody_receipts_locked(
        &self,
        conversation: &str,
        kind: CustodyReceiptKind,
        occurrence: &[u8; 32],
        _lease: &fs::File,
    ) -> Result<bool> {
        let paths = self.append_receipt_paths()?;
        Ok(
            self.has_custody_staging_paths(conversation, Some((kind, occurrence)), &paths)?
                || self
                    .read_locked_append_receipts_at(&[conversation], paths)?
                    .iter()
                    .any(|(_, receipt, _)| {
                        receipt.custody_plan().is_none_or(|native| {
                            native.source().kind() != kind
                                || native.source().occurrence() != *occurrence
                        })
                    }),
        )
    }

    /// Preserves ordinary row-only admission and its v1 recovery contract.
    #[cfg(any(test, feature = "test-support"))]
    pub fn accept_append_receipt(
        &self,
        entries: &[TranscriptEntry],
        generation: u64,
    ) -> Result<()> {
        self.accept_transcript_append_receipt(
            &TranscriptAppendBatch::rows(entries.to_vec())?,
            generation,
        )
    }

    /// Durably accepts all rows and optional initial authority in one owner.
    /// Initial projections are published before success; failures leave their
    /// complete receipt available for exact recovery rather than a partial ACK.
    pub fn accept_transcript_append_receipt(
        &self,
        batch: &TranscriptAppendBatch,
        generation: u64,
    ) -> Result<()> {
        initial_projection::require_supported_initial_projection(batch.initial_compaction_epoch())?;
        let receipt = AppendReceipt::from_batch(batch, generation)?;
        let (lease, recovered_history) = if batch.row_accounting().is_some() {
            self.acquire_ordinary_transcript_lock(&receipt.conversation_id, None)?
        } else {
            (
                self.acquire_conversation_lock(&receipt.conversation_id)?,
                false,
            )
        };
        self.accept_prepared_transcript_receipt_locked(batch, &receipt, &lease, false)
            .map(drop)
            .map_err(|error| error.after_prior_history_recovery(recovered_history))
    }

    /// Publishes and settles an initial child receipt without releasing or
    /// recovering the original destination lane.
    pub(super) fn publish_fork_initial_receipt_locked(
        &self,
        batch: &TranscriptAppendBatch,
        lease: &fs::File,
    ) -> Result<()> {
        if !batch.has_initial_authority() {
            return Err(TranscriptStoreError::invalid_args(
                "fork history requires an initial authority proposal",
            ));
        }
        let receipt = AppendReceipt::from_batch(batch, 1)?;
        let admitted =
            self.accept_prepared_transcript_receipt_locked(batch, &receipt, lease, false)?;
        self.settle_append_receipt_in_directory(
            batch,
            &receipt,
            lease,
            None,
            &admitted.directory,
            Some(&admitted),
        )
    }

    /// Syncs an ordinary receipt and returns its original physical selection.
    /// The caller owns the selection until write settlement or explicit recovery.
    pub fn accept_ordinary_receipt_selection(
        &self,
        batch: &TranscriptAppendBatch,
        generation: u64,
    ) -> Result<OrdinaryReceiptSelection> {
        if batch.row_accounting().is_none() || batch.has_initial_authority() {
            return Err(TranscriptStoreError::invalid_args(
                "ordinary receipt selection requires ordinary row accounting",
            ));
        }
        let receipt = AppendReceipt::from_batch(batch, generation)?;
        let (lease, recovered_history) =
            self.acquire_ordinary_transcript_lock(&receipt.conversation_id, None)?;
        let admitted = self
            .accept_prepared_transcript_receipt_locked(batch, &receipt, &lease, false)
            .map_err(|error| error.after_prior_history_recovery(recovered_history))?;
        Ok(OrdinaryReceiptSelection {
            admitted: std::sync::Arc::new(OrdinaryReceiptFiles {
                root: admitted.root,
                directory: admitted.directory,
                file: admitted.file,
                receipt_name: receipt.filename(),
                receipt_digest: receipt.digest,
                settled: std::sync::atomic::AtomicBool::new(false),
            }),
        })
    }

    /// Checks the original proposal and retained parents independently of the
    /// journal name, which is absent only after positively proven retirement.
    fn check_ordinary_receipt_parent(
        &self,
        selection: &OrdinaryReceiptSelection,
        receipt: &AppendReceipt,
    ) -> Result<()> {
        let selected = &selection.admitted;
        if selected.receipt_name != receipt.filename() || selected.receipt_digest != receipt.digest
        {
            return Err(TranscriptStoreError::conflict(
                "transcript receipt does not match its admitted proposal",
            ));
        }
        self.check_append_receipt_root(&selected.root)?;
        check_receipt_directory_selection(&self.append_receipt_directory(), &selected.directory)
    }

    /// Rejects a different root or replaced journal before live recovery.
    fn check_ordinary_receipt_selection(
        &self,
        selection: &OrdinaryReceiptSelection,
        receipt: &AppendReceipt,
    ) -> Result<()> {
        self.check_ordinary_receipt_parent(selection, receipt)?;
        let selected = &selection.admitted;
        let retained = fstat(&selected.file).map_err(std::io::Error::from)?;
        let named = statat(
            &selected.directory,
            selected.receipt_name.as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        );
        match named {
            Ok(named)
                if FileType::from_raw_mode(named.st_mode) == FileType::RegularFile
                    && named.st_nlink == 1
                    && (named.st_dev, named.st_ino) == (retained.st_dev, retained.st_ino) =>
            {
                Ok(())
            }
            Ok(_) | Err(rustix::io::Errno::NOENT) => Err(TranscriptStoreError::conflict(
                "transcript receipt changed since original admission",
            )),
            Err(error) => Err(std::io::Error::from(error).into()),
        }
    }

    /// Checks an already retired selection without acquiring recovery or
    /// allowing a new write against a replacement receipt.
    fn check_retired_ordinary_receipt(
        &self,
        selection: &OrdinaryReceiptSelection,
        receipt: &AppendReceipt,
    ) -> Result<()> {
        self.check_ordinary_receipt_parent(selection, receipt)?;
        let selected = &selection.admitted;
        match statat(
            &selected.directory,
            selected.receipt_name.as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Err(rustix::io::Errno::NOENT) => Ok(()),
            Ok(_) => Err(TranscriptStoreError::conflict(
                "retired transcript receipt name has been reused",
            )),
            Err(error) => Err(std::io::Error::from(error).into()),
        }
    }

    /// Checks raw and placement destinations before recovery opens either.
    /// Retains whether the acquisition settled an earlier edit or rewrite.
    fn acquire_ordinary_transcript_lock(
        &self,
        conversation_id: &str,
        check_selection: Option<&dyn Fn() -> Result<()>>,
    ) -> Result<(fs::File, bool)> {
        use crate::OrdinaryAppendFailureStage::{PreAdmissionRecovery, Prepare};
        let prepare = |error: TranscriptStoreError| error.at_ordinary_append_stage(Prepare);
        let recovery =
            |error: TranscriptStoreError| error.at_ordinary_append_stage(PreAdmissionRecovery);
        if let Some(check) = check_selection {
            check().map_err(prepare)?;
        }
        let lease = self
            .acquire_conversation_lock_without_recovery(conversation_id)
            .map_err(prepare)?;
        if let Some(check) = check_selection {
            check().map_err(prepare)?;
        }
        self.check_ordinary_transcript_destination(conversation_id)
            .map_err(prepare)?;
        if let Some(check) = check_selection {
            check().map_err(prepare)?;
        }
        let recovered_raw = self
            .reconcile_raw_revision_intent_locked(conversation_id)
            .map_err(recovery)?;
        if let Some(check) = check_selection {
            check().map_err(|error| recovery(error).after_prior_history_recovery(recovered_raw))?;
        }
        let recovered_origins = self
            .recover_row_origins_rewrite_locked(conversation_id)
            .map_err(|error| recovery(error).after_prior_history_recovery(recovered_raw))?;
        Ok((lease, recovered_raw || recovered_origins))
    }

    /// Rejects aliases already present in the payload directory, raw file or
    /// row-origin database family. This does not pin paths against concurrent
    /// replacement or establish physical ownership across conversations.
    fn check_ordinary_transcript_destination(&self, conversation_id: &str) -> Result<()> {
        let directory = self.root.join(conversation_id);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(TranscriptStoreError::conflict(
                    "ordinary transcript destination is not a real directory",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let raw = self.transcript_path_for(conversation_id)?;
        Self::check_ordinary_raw_path(&raw)?;
        // Recovery can name the legacy layout independently of the current
        // read fallback, and a legacy file can exist without a directory.
        let legacy = self.legacy_transcript_path_for(conversation_id)?;
        if legacy != raw {
            Self::check_ordinary_raw_path(&legacy)?;
        }
        self.check_ordinary_summary_destination(conversation_id)?;
        super::row_origins::check_ordinary_placement_destination(&directory)
    }

    /// Allows an absent raw file but does not follow a final symlink.
    fn check_ordinary_raw_path(path: &Path) -> Result<()> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                #[cfg(unix)]
                if metadata.is_file() && metadata.nlink() != 1 {
                    return Err(TranscriptStoreError::conflict(
                        "ordinary transcript raw file does not have exactly one link",
                    ));
                }
                if !metadata.is_file() {
                    return Err(TranscriptStoreError::invalid_state(
                        "ordinary transcript path is not a regular file",
                    ));
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Admits the receipt prepared from this same immutable batch while its
    /// caller retains the exact conversation lease. Never reacquires that lane.
    pub(super) fn accept_prepared_transcript_receipt_locked(
        &self,
        batch: &TranscriptAppendBatch,
        receipt: &AppendReceipt,
        lease: &fs::File,
        capture_extension: bool,
    ) -> Result<AdmittedAppendReceipt> {
        initial_projection::require_supported_initial_projection(batch.initial_compaction_epoch())?;
        let admitted = self.retain_prepared_transcript_receipt_locked(
            batch,
            receipt,
            lease,
            capture_extension,
            None,
        )?;
        self.reconcile_initial_projection_locked(batch, lease)?;
        Ok(admitted)
    }

    /// Reuses the exact journal while revalidating overlap under the current lease.
    fn retain_selected_ordinary_receipt_locked(
        &self,
        batch: &TranscriptAppendBatch,
        receipt: &AppendReceipt,
        lease: &fs::File,
        selection: &OrdinaryReceiptSelection,
    ) -> Result<AdmittedAppendReceipt> {
        self.retain_prepared_transcript_receipt_locked(batch, receipt, lease, true, Some(selection))
    }

    /// Retains only the original immutable intent under its caller's lease.
    /// Journal durability alone grants no initial-projection readiness or ACK.
    fn retain_prepared_transcript_receipt_locked(
        &self,
        batch: &TranscriptAppendBatch,
        receipt: &AppendReceipt,
        lease: &fs::File,
        capture_extension: bool,
        selection: Option<&OrdinaryReceiptSelection>,
    ) -> Result<AdmittedAppendReceipt> {
        // Keep the durability parent chosen before inventory. Follow a configured
        // root symlink as before, but don't switch roots during admission.
        let root = match selection {
            Some(selection) => selection.admitted.root.try_clone()?,
            None => OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY)
                .open(&self.root)?,
        };
        let payload = if batch.row_accounting().is_some() {
            self.check_ordinary_transcript_destination(&receipt.conversation_id)?;
            let path = self.root.join(&receipt.conversation_id);
            let selected = match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&path)
            {
                Ok(directory) => Some(directory),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            Some((path, selected))
        } else {
            None
        };
        // Inventory and receipt sync may wait on I/O. A retained descriptor
        // detects a changed owner at each boundary, but does not pin the
        // namespace or bind SQLite's later pathname-based I/O.
        let check_payload_owner = || -> Result<()> {
            match selection {
                Some(selection) => self.check_ordinary_receipt_selection(selection, receipt)?,
                None => self.check_append_receipt_root(&root)?,
            }
            let Some((path, selected)) = &payload else {
                return Ok(());
            };
            let unchanged = match (fs::symlink_metadata(path), selected) {
                (Ok(named), Some(directory)) => {
                    let opened = directory.metadata()?;
                    named.is_dir() && (named.dev(), named.ino()) == (opened.dev(), opened.ino())
                }
                (Err(error), None) if error.kind() == std::io::ErrorKind::NotFound => true,
                (Err(error), _) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => false,
            };
            if !unchanged {
                return Err(TranscriptStoreError::conflict(
                    "ordinary transcript payload directory changed during receipt admission",
                ));
            }
            self.check_acquired_conversation_lock(&receipt.conversation_id, lease)
        };
        let entries = batch.entries();
        check_payload_owner()?;
        let (inventory_directory, paths) =
            self.append_receipt_inventory(Some(&receipt.conversation_id), Some(&root))?;
        check_payload_owner()?;
        if let Some((path, _)) = &payload {
            // Check the placement family before SQLite can consume a journal.
            // The RAW inspection below independently qualifies its opened file.
            super::row_origins::check_ordinary_placement_destination(path)?;
        }
        let inventory_directory = inventory_directory.as_ref();
        let names = batch.row_accounting().map(|_| {
            let published = receipt.filename();
            let staging = format!("{published}.tmp");
            let observed = paths.iter().any(|path| {
                path.file_name().is_some_and(|name| {
                    name == OsStr::new(&published) || name == OsStr::new(&staging)
                })
            });
            (published, staging, observed)
        });
        let pending = self.read_append_admission_receipts_locked(
            &receipt.conversation_id,
            inventory_directory,
            paths,
        )?;
        // A pending physical write cannot be adopted by a newly minted
        // receipt, even if the text happens to be identical.
        if let Some(owner) = self.sealed_suffix_owner(&receipt.conversation_id)?
            && (receipt.suffix_owner() != owner
                || !pending
                    .iter()
                    .any(|(_, original, _)| original.suffix_owner() == owner))
        {
            return Err(TranscriptStoreError::conflict(
                "original RAW suffix receipt required",
            ));
        }
        // Check every overlapping frame, including old sealed rows.
        let (committed_count, extension) = match self.inspect_receipt_overlap_for_append_locked(
            &receipt.conversation_id,
            entries,
            capture_extension,
        ) {
            Ok((count, true, extension)) => (count, extension),
            Ok((_, false, _)) => {
                let error = TranscriptStoreError::conflict(
                    "transcript receipt conflicts with durable contents",
                );
                return Err(if let Some((published, staging, observed)) = names {
                    error.mark_verified_receipt_overlap_mismatch(
                        !observed
                            && self.observe_overlap_receipt_artifacts_absent(
                                inventory_directory,
                                &published,
                                &staging,
                            ),
                    )
                } else {
                    error
                });
            }
            Err(error) if error.kind() == TranscriptStoreErrorKind::NotFound => (0, None),
            Err(error) => return Err(error),
        };
        self.check_initial_projection_admission_locked(batch, &pending, committed_count)?;
        self.check_ordinary_accounting_admission_locked(batch, &pending, committed_count)?;
        let mut next_sequence = committed_count.checked_add(1).ok_or_else(|| {
            TranscriptStoreError::invalid_state("transcript receipt sequence overflow")
        })?;
        let covered = pending
            .iter()
            .filter(|(_, existing, _)| existing.conversation_id == receipt.conversation_id)
            .flat_map(|(_, _, rows)| rows.iter().map(|row| row.sequence))
            .collect::<std::collections::BTreeSet<_>>();
        if receipt.first_sequence > next_sequence {
            for sequence in covered.range(next_sequence..receipt.first_sequence) {
                if *sequence != next_sequence {
                    break;
                }
                next_sequence = next_sequence.checked_add(1).ok_or_else(|| {
                    TranscriptStoreError::invalid_state("transcript receipt sequence overflow")
                })?;
            }
            if receipt.first_sequence > next_sequence {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript receipt is waiting for an earlier entry",
                ));
            }
        }
        for (_, existing, rows) in &pending {
            if existing.conversation_id != receipt.conversation_id {
                continue;
            }
            if existing.first_sequence == receipt.first_sequence
                && existing.generation == receipt.generation
            {
                if rows.as_slice() == entries
                    && existing.compaction_epoch == receipt.compaction_epoch
                    && existing.initial_row_accounting == receipt.initial_row_accounting
                    && existing.row_accounting == receipt.row_accounting
                    && existing.initial_replay_epoch == receipt.initial_replay_epoch
                {
                    let directory = inventory_directory.ok_or_else(|| {
                        TranscriptStoreError::invalid_state(
                            "receipt missing its inventory directory",
                        )
                    })?;
                    check_payload_owner()?;
                    let file = self.sync_existing_append_receipt(
                        batch, existing, directory, &root, selection,
                    )?;
                    check_payload_owner()?;
                    return Ok(AdmittedAppendReceipt {
                        root,
                        directory: directory.try_clone()?,
                        file,
                        extension,
                    });
                }
                return Err(TranscriptStoreError::conflict(
                    "transcript receipt identity changed",
                ));
            }
            if receipt.compaction_epoch.is_some()
                && existing.compaction_epoch.is_some()
                && receipt.compaction_epoch != existing.compaction_epoch
            {
                return Err(TranscriptStoreError::conflict(
                    "transcript receipts claim different initial projections",
                ));
            }
            if rows.iter().any(|row| {
                entries
                    .iter()
                    .any(|entry| row.sequence == entry.sequence && row != entry)
            }) {
                return Err(TranscriptStoreError::conflict(
                    "transcript receipt overlaps conflicting content",
                ));
            }
        }
        if selection.is_some() {
            return Err(TranscriptStoreError::conflict(
                "selected ordinary transcript receipt is missing from inventory",
            ));
        }
        self.check_peer_control_append_locked(
            &receipt.conversation_id,
            entries.iter().filter(|row| row.sequence > committed_count),
            pending.iter().flat_map(|(_, _, rows)| rows).chain(entries),
        )?;
        let directory_path = self.append_receipt_directory();
        check_payload_owner()?;
        let directory = if let Some(original) = inventory_directory {
            original.try_clone()?
        } else {
            self.provision_append_receipt_directory(&root)?
        };
        check_payload_owner()?;
        check_receipt_directory_selection(&directory_path, &directory)?;
        directory.set_permissions(fs::Permissions::from_mode(0o700))?;
        let name = receipt.filename();
        let temporary = format!("{name}.tmp");
        match statat(&directory, temporary.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {
                unlinkat(&directory, temporary.as_str(), AtFlags::empty())
                    .map_err(std::io::Error::from)?;
            }
            Ok(_) => {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript receipt staging path is not a regular file",
                ));
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        let bytes = serde_json::to_vec(&receipt).map_err(|error| {
            TranscriptStoreError::invalid_state(format!(
                "transcript receipt encode failed: {error}"
            ))
        })?;
        let mut file = fs::File::from(
            openat(
                &directory,
                temporary.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )
            .map_err(std::io::Error::from)?,
        );
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        #[cfg(test)]
        {
            let barrier = self.receipt_publication_barrier.lock().unwrap().take();
            if let Some(barrier) = barrier {
                barrier.observed.send(()).unwrap();
                barrier
                    .resume
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
            }
        }
        check_payload_owner()?;
        check_receipt_directory_selection(&directory_path, &directory)?;
        // Recheck the staged entry before moving it. Source qualification and
        // rename are distinct operations under the conversation lease.
        let opened = fstat(&file).map_err(std::io::Error::from)?;
        let staged = statat(&directory, temporary.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(std::io::Error::from)?;
        if (opened.st_dev, opened.st_ino) != (staged.st_dev, staged.st_ino) {
            return Err(TranscriptStoreError::conflict(
                "transcript receipt staging file changed during publication",
            ));
        }
        match renameat_with(
            &directory,
            temporary.as_str(),
            &directory,
            name.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => {
                return Err(TranscriptStoreError::conflict(
                    "transcript receipt destination appeared during publication",
                ));
            }
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        directory.sync_all()?;
        root.sync_all()?;
        check_payload_owner()?;
        check_receipt_directory_selection(&directory_path, &directory)?;
        let selected = statat(&directory, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(std::io::Error::from)?;
        if (selected.st_dev, selected.st_ino) != (opened.st_dev, opened.st_ino) {
            return Err(TranscriptStoreError::conflict(
                "transcript receipt changed during admission",
            ));
        }
        Ok(AdmittedAppendReceipt {
            root,
            directory,
            file,
            extension,
        })
    }

    /// Checks the configured root against the retained durability descriptor.
    /// This observes selection, not a lease on the configured path.
    fn check_append_receipt_root(&self, root: &fs::File) -> Result<()> {
        let changed = || TranscriptStoreError::conflict("transcript receipt store root changed");
        let named = match fs::metadata(&self.root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
            Err(error) => return Err(error.into()),
        };
        let opened = root.metadata()?;
        if !named.is_dir() || (named.dev(), named.ino()) != (opened.dev(), opened.ino()) {
            return Err(changed());
        }
        Ok(())
    }

    /// Requalifies the retained payload before repairing mode and durability.
    /// The inventory routes this lookup but does not authorize pathname writes.
    fn sync_existing_append_receipt(
        &self,
        batch: &TranscriptAppendBatch,
        expected: &AppendReceipt,
        directory: &fs::File,
        root: &fs::File,
        selection: Option<&OrdinaryReceiptSelection>,
    ) -> Result<fs::File> {
        let directory_path = self.append_receipt_directory();
        check_receipt_directory_selection(&directory_path, directory)?;
        let name = expected.filename();
        let changed =
            || TranscriptStoreError::conflict("transcript receipt changed during admission");
        let inspect = || {
            statat(directory, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(std::io::Error::from)
                .map_err(TranscriptStoreError::from)
        };
        let inspected = inspect()?;
        if FileType::from_raw_mode(inspected.st_mode) != FileType::RegularFile
            || inspected.st_nlink != 1
        {
            return Err(changed());
        }
        let mut file = fs::File::from(
            openat(
                directory,
                name.as_str(),
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(std::io::Error::from)?,
        );
        let opened = fstat(&file).map_err(std::io::Error::from)?;
        let same_entry = |selected: rustix::fs::Stat| {
            FileType::from_raw_mode(selected.st_mode) == FileType::RegularFile
                && selected.st_nlink == 1
                && (selected.st_dev, selected.st_ino) == (inspected.st_dev, inspected.st_ino)
        };
        if !same_entry(opened) {
            return Err(changed());
        }
        if let Some(selection) = selection {
            let original = fstat(&selection.admitted.file).map_err(std::io::Error::from)?;
            if !same_entry(original) {
                return Err(changed());
            }
        }
        let mut stored = Vec::new();
        file.read_to_end(&mut stored)?;
        let actual: AppendReceipt = serde_json::from_slice(&stored).map_err(|error| {
            TranscriptStoreError::invalid_state(format!(
                "transcript receipt decode failed: {error}"
            ))
        })?;
        if actual.version != expected.version
            || actual.filename() != name
            || actual.digest != expected.digest
            || actual.batch()? != *batch
        {
            return Err(changed());
        }
        let check_selection = || -> Result<()> {
            self.check_append_receipt_root(root)?;
            check_receipt_directory_selection(&directory_path, directory)?;
            if !same_entry(inspect()?) {
                return Err(changed());
            }
            Ok(())
        };
        check_selection()?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        directory.set_permissions(fs::Permissions::from_mode(0o700))?;
        directory.sync_all()?;
        root.sync_all()?;
        check_selection()?;
        Ok(file)
    }

    /// Seeds a genuine historical selective intent through the original journal
    /// encoder/owner for migration tests. It never publishes, settles or grants
    /// actor readiness, and is unavailable to product callers.
    #[cfg(any(test, feature = "test-support"))]
    pub fn retain_legacy_initial_receipt_fixture(
        &self,
        batch: &TranscriptAppendBatch,
        generation: u64,
    ) -> Result<()> {
        if initial_projection::require_supported_initial_projection(
            batch.initial_compaction_epoch(),
        )
        .is_ok()
        {
            return Err(TranscriptStoreError::invalid_args(
                "historical receipt fixture requires selective state",
            ));
        }
        let receipt = AppendReceipt::from_batch(batch, generation)?;
        let lease = self.acquire_conversation_lock(&receipt.conversation_id)?;
        self.retain_prepared_transcript_receipt_locked(batch, &receipt, &lease, false, None)
            .map(drop)
    }

    /// Returns exact pending rows in chronological order for recovery tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pending_append_receipts(&self) -> Result<Vec<Vec<TranscriptEntry>>> {
        let mut receipts = self.read_append_receipts()?;
        receipts.sort_by(|left, right| {
            (
                &left.1.conversation_id,
                left.1.first_sequence,
                left.1.generation,
            )
                .cmp(&(
                    &right.1.conversation_id,
                    right.1.first_sequence,
                    right.1.generation,
                ))
        });
        Ok(receipts.into_iter().map(|(_, _, rows)| rows).collect())
    }

    /// Reconciles accepted batches with the durable archive off the actor.
    /// Failure leaves the receipt available for a later checked recovery.
    pub fn recover_append_receipts(&self) -> Result<()> {
        let receipts = self
            .read_append_receipts()?
            .into_iter()
            .filter(|(_, receipt, _)| receipt.custody_plan().is_none())
            .collect::<Vec<_>>();
        self.preflight_append_recovery(&receipts)?;
        self.replay_append_receipts(receipts)
    }

    /// Checks the entire selected recovery inventory before replay writes rows.
    /// Returns the prospective contiguous frontier of each checked owner, not
    /// evidence that the pending suffix has already been durably published.
    fn preflight_append_recovery<'a>(
        &self,
        receipts: &'a [(PathBuf, AppendReceipt, Vec<TranscriptEntry>)],
    ) -> Result<std::collections::BTreeMap<&'a str, u64>> {
        self.preflight_initial_projection_receipts(receipts)?;
        let claimed = self.preflight_ordinary_accounting_receipts(receipts)?;
        let mut frontiers = std::collections::BTreeMap::new();
        // Detect conflicting committed history across every conversation
        // before replay mutates any archive. The append path repeats these
        // checks under its conversation lock when it actually writes.
        for conversation_id in receipts
            .iter()
            .map(|(_, receipt, _)| receipt.conversation_id.as_str())
            .collect::<std::collections::BTreeSet<_>>()
        {
            // The scan must observe the selected source without entering edit
            // recovery here. Replay acquires its own lease and rechecks it.
            let _lease = self.acquire_conversation_lock_without_recovery(conversation_id)?;
            let (_, frontier, _, _) =
                self.checked_append_frontier_locked(conversation_id, receipts, &claimed)?;
            frontiers.insert(conversation_id, frontier);
        }
        Ok(frontiers)
    }

    /// Explicit resume may observe a receipt, but only its original owner can
    /// settle it. Reject incomplete or contradictory retained history.
    pub(super) fn check_direct_resume_receipts_locked(
        &self,
        conversation: &str,
        committed: u64,
    ) -> Result<()> {
        let (directory, paths) = self.append_receipt_inventory(Some(conversation), None)?;
        let receipts =
            self.read_append_admission_receipts_locked(conversation, directory.as_ref(), paths)?;
        if receipts.is_empty() {
            return Ok(());
        }
        let claims = ordinary_accounting::ordinary_receipt_claims(&receipts)?;
        let (observed, frontier, pending, _) =
            self.checked_append_frontier_locked(conversation, &receipts, &claims)?;
        if observed != committed || frontier != committed || pending.is_some() {
            return Err(TranscriptStoreError::conflict(
                "saved conversation has unsettled transcript history; recover it in the owning session before resuming",
            ));
        }
        self.preflight_initial_projection_receipts_locked(&receipts)?;
        for (_, receipt, _) in &receipts {
            let batch = receipt.batch()?;
            self.verify_initial_projection_committed_locked(&batch)?;
            self.verify_ordinary_accounting_committed_locked(&batch)?;
        }
        Ok(())
    }

    /// Checks exact overlap and contiguous suffix under the original lease.
    /// Returns the committed and prospective frontiers and any interrupted writer.
    fn checked_append_frontier_locked(
        &self,
        conversation_id: &str,
        receipts: &[ordinary_accounting::StoredReceipt],
        claimed: &ordinary_accounting::ReceiptRowClaims<'_>,
    ) -> Result<(u64, u64, Option<String>, u64)> {
        let pending = self.preflight_sealed_suffix(
            conversation_id,
            receipts
                .iter()
                .filter(|(_, r, _)| r.conversation_id == conversation_id)
                .map(|(_, r, rows)| (r.suffix_owner(), rows.as_slice())),
        )?;
        let committed_count = if let Some((count, _, _)) = &pending {
            *count
        } else {
            match self.inspect_claimed_transcript_rows_locked(conversation_id, |sequence| {
                claimed.get(&(conversation_id, sequence)).copied()
            }) {
                Ok((count, true)) => count,
                Ok((_, false)) => {
                    return Err(TranscriptStoreError::conflict(
                        "transcript recovery receipt conflicts with durable contents",
                    ));
                }
                Err(error) if error.kind() == TranscriptStoreErrorKind::NotFound => 0,
                Err(error) => return Err(error),
            }
        };
        let mut next = committed_count.checked_add(1).ok_or_else(|| {
            TranscriptStoreError::invalid_state("transcript recovery sequence overflow")
        })?;
        for (&(_, sequence), _) in
            claimed.range((conversation_id, next)..=(conversation_id, u64::MAX))
        {
            if sequence != next {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript recovery receipts are missing an earlier entry",
                ));
            }
            next = next.checked_add(1).ok_or_else(|| {
                TranscriptStoreError::invalid_state("transcript recovery sequence overflow")
            })?;
        }
        let published = pending
            .as_ref()
            .map_or(committed_count, |(_, _, count)| *count);
        Ok((
            committed_count,
            next - 1,
            pending.map(|(_, owner, _)| owner),
            published,
        ))
    }

    /// Replays only inventories already checked by the caller's recovery policy.
    fn replay_append_receipts(
        &self,
        receipts: Vec<(PathBuf, AppendReceipt, Vec<TranscriptEntry>)>,
    ) -> Result<()> {
        let mut receipts = receipts
            .into_iter()
            .map(|(_, receipt, entries)| (receipt, entries))
            .collect::<Vec<_>>();
        receipts.sort_by(|left, right| {
            (
                &left.0.conversation_id,
                left.0.first_sequence,
                left.0.generation,
            )
                .cmp(&(
                    &right.0.conversation_id,
                    right.0.first_sequence,
                    right.0.generation,
                ))
        });
        // An interrupted writer may have started after an older, overlapping
        // receipt was admitted. Finish that writer before idempotent retries.
        for group in receipts.chunk_by_mut(|a, b| a.0.conversation_id == b.0.conversation_id) {
            if let Some(owner) = self.sealed_suffix_owner(&group[0].0.conversation_id)? {
                let index = group
                    .iter()
                    .position(|(r, _)| r.suffix_owner() == owner)
                    .ok_or_else(|| TranscriptStoreError::conflict("missing RAW suffix owner"))?;
                group[..=index].rotate_right(1);
            }
        }
        for (receipt, _) in receipts {
            let batch = receipt.batch()?;
            if initial_projection::require_supported_initial_projection(
                batch.initial_compaction_epoch(),
            )
            .is_err()
            {
                // Full-snapshot preflight and settlement both require the exact
                // original complete old publication; never republish its format.
                self.settle_transcript_append_receipt(&batch, receipt.generation)?;
                continue;
            }
            if batch.row_accounting().is_some() {
                self.commit_accounted_transcript_batch(&batch, receipt.generation)?;
                continue;
            }
            self.accept_transcript_append_receipt(&batch, receipt.generation)?;
            if !batch.has_initial_authority() {
                self.append_many(batch.entries())?;
            }
            self.settle_transcript_append_receipt(&batch, receipt.generation)?;
        }
        Ok(())
    }

    /// Retires only a matching durable receipt after exact archive reconciliation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn settle_append_receipt(
        &self,
        entries: &[TranscriptEntry],
        generation: u64,
    ) -> Result<()> {
        self.settle_transcript_append_receipt(
            &TranscriptAppendBatch::rows(entries.to_vec())?,
            generation,
        )
    }

    /// Retires only the exact complete payload after rows and initial authority
    /// are proven durable. Missing receipts require the same idempotence proof.
    pub fn settle_transcript_append_receipt(
        &self,
        batch: &TranscriptAppendBatch,
        generation: u64,
    ) -> Result<()> {
        let receipt = AppendReceipt::from_batch(batch, generation)?;
        let _lock = self.acquire_conversation_lock(&receipt.conversation_id)?;
        self.settle_prepared_transcript_receipt_locked(batch, &receipt, &_lock, None)
    }

    /// Retires the same prepared payload under an already-held source lease.
    /// Raw bytes, original placement and receipt identity are still verified.
    fn settle_prepared_transcript_receipt_locked(
        &self,
        batch: &TranscriptAppendBatch,
        receipt: &AppendReceipt,
        lease: &fs::File,
        source: Option<&ordinary_accounting::ReconciledOrdinaryAppend>,
    ) -> Result<()> {
        let directory_path = self.append_receipt_directory();
        let directory = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&directory_path)
        {
            Ok(directory) => directory,
            Err(error) if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript receipt directory is not a real directory",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return self.verify_settling_append_receipt(batch, source, false);
            }
            Err(error) => return Err(error.into()),
        };
        self.settle_append_receipt_in_directory(batch, receipt, lease, source, &directory, None)
    }

    /// Live settlement uses the admitted root, directory and file; standalone
    /// recovery may instead qualify the currently selected receipt or prove
    /// that the exact batch has already settled.
    fn settle_append_receipt_in_directory(
        &self,
        batch: &TranscriptAppendBatch,
        receipt: &AppendReceipt,
        lease: &fs::File,
        source: Option<&ordinary_accounting::ReconciledOrdinaryAppend>,
        directory: &fs::File,
        admitted: Option<&AdmittedAppendReceipt>,
    ) -> Result<()> {
        let directory_path = &self.append_receipt_directory();
        let check_directory = || {
            if let Some(admitted) = admitted {
                self.check_append_receipt_root(&admitted.root)?;
            }
            check_receipt_directory_selection(directory_path, directory)
        };
        check_directory()?;
        let name = receipt.filename();
        let changed =
            || TranscriptStoreError::conflict("transcript receipt file changed during settlement");
        // Reject existing special entries before opening them. Keep the
        // descriptor check below: the name can change after this inspection.
        let inspected = match statat(directory, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => stat,
            Ok(_) => {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript receipt is not a regular file",
                ));
            }
            Err(rustix::io::Errno::NOENT) if admitted.is_some() => return Err(changed()),
            Err(rustix::io::Errno::NOENT) => {
                self.verify_settling_append_receipt(batch, source, false)?;
                return check_directory();
            }
            Err(error) => return Err(std::io::Error::from(error).into()),
        };
        if let Some(admitted) = admitted {
            let admitted = fstat(&admitted.file).map_err(std::io::Error::from)?;
            if (inspected.st_dev, inspected.st_ino) != (admitted.st_dev, admitted.st_ino) {
                return Err(changed());
            }
        }
        let mut file = match openat(
            directory,
            name.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => fs::File::from(file),
            Err(rustix::io::Errno::LOOP) => {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript receipt is not a regular file",
                ));
            }
            Err(rustix::io::Errno::NOENT) => {
                return Err(TranscriptStoreError::conflict(
                    "transcript receipt file changed during settlement",
                ));
            }
            Err(error) => return Err(std::io::Error::from(error).into()),
        };
        let opened = fstat(&file).map_err(std::io::Error::from)?;
        if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile {
            return Err(TranscriptStoreError::invalid_state(
                "transcript receipt is not a regular file",
            ));
        }
        if (opened.st_dev, opened.st_ino) != (inspected.st_dev, inspected.st_ino) {
            return Err(TranscriptStoreError::conflict(
                "transcript receipt file changed during settlement",
            ));
        }
        let mut stored = Vec::new();
        file.read_to_end(&mut stored)?;
        let actual: AppendReceipt = serde_json::from_slice(&stored).map_err(|error| {
            TranscriptStoreError::invalid_state(format!(
                "transcript receipt decode failed: {error}"
            ))
        })?;
        if actual.version != receipt.version
            || actual.conversation_id != receipt.conversation_id
            || actual.first_sequence != receipt.first_sequence
            || actual.generation != receipt.generation
            || actual.digest != receipt.digest
            || actual.batch()? != *batch
        {
            return Err(TranscriptStoreError::conflict(
                "transcript receipt changed before settlement",
            ));
        }
        // The receipt is the only recovery source until every row is proven
        // durable. A partial or damaged archive must leave it replayable.
        #[cfg(test)]
        {
            let barrier = self.receipt_settlement_scan_barrier.lock().unwrap().take();
            if let Some(barrier) = barrier {
                barrier.observed.send(()).unwrap();
                barrier
                    .resume
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
            }
        }
        if batch.row_accounting().is_some() {
            self.check_acquired_conversation_lock(&receipt.conversation_id, lease)?;
        }
        check_directory()?;
        self.verify_settling_append_receipt(batch, source, true)?;
        check_directory()?;
        let selected = statat(directory, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(std::io::Error::from)?;
        if (selected.st_dev, selected.st_ino) != (opened.st_dev, opened.st_ino) {
            return Err(TranscriptStoreError::conflict(
                "transcript receipt file changed during settlement",
            ));
        }
        if batch.row_accounting().is_some() {
            self.check_acquired_conversation_lock(&receipt.conversation_id, lease)?;
        }
        unlinkat(directory, name.as_str(), AtFlags::empty()).map_err(std::io::Error::from)?;
        directory.sync_all()?;
        check_directory()?;
        Ok(())
    }

    /// Treats an absent receipt as an idempotent late settlement only when the
    /// entire exact batch is already committed in a valid archive.
    fn verify_missing_append_receipt(&self, batch: &TranscriptAppendBatch) -> Result<()> {
        self.verify_settling_append_receipt(batch, None, false)
    }

    /// Checks the complete archive and placement before acknowledging or
    /// removing the receipt. A reconciled source cannot fall back to a reopen.
    fn verify_settling_append_receipt(
        &self,
        batch: &TranscriptAppendBatch,
        source: Option<&ordinary_accounting::ReconciledOrdinaryAppend>,
        receipt_present: bool,
    ) -> Result<()> {
        let entries = batch.entries();
        let conversation_id = batch.conversation_id();
        let (count, exact_overlap) = match source {
            Some(source) => {
                source.check_placement()?;
                self.inspect_reconciled_receipt_overlap_locked(
                    conversation_id,
                    entries,
                    &source.raw,
                    &source.connection,
                )?
            }
            None => self.inspect_receipt_overlap_locked(conversation_id, entries)?,
        };
        if !exact_overlap {
            // Settlement may follow a write whose callback was lost. This is
            // a permanent conflict, not evidence of a fresh pre-RAW refusal.
            return Err(TranscriptStoreError::conflict(
                "transcript receipt conflicts with durable contents",
            ));
        }
        if entries.last().is_some_and(|entry| entry.sequence > count) {
            return Err(TranscriptStoreError::invalid_state(if receipt_present {
                "transcript receipt has uncommitted or conflicting rows"
            } else {
                "missing transcript receipt has uncommitted or conflicting rows"
            }));
        }
        self.verify_initial_projection_committed_locked(batch)?;
        if let Some(source) = source {
            source.verify_accounting(self, batch)?;
            self.check_reconciled_raw_source_locked(conversation_id, &source.raw)?;
            source.check_placement()?;
        } else {
            self.verify_ordinary_accounting_committed_locked(batch)?;
        }
        Ok(())
    }
}
