//! Exact image qualification for an interrupted ordinary presentation append.
//! A decoded record or a matching image is not publication authority. The
//! caller must separately qualify the selected destination and own its lease.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Result, TranscriptStoreError};

use super::{AgentPresentationEntry, AgentTranscriptStore};

mod tests;

const VERSION: u8 = 1;
const MAX_HEADER_BYTES: u64 = 4096;
const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;
// This offline qualifier decodes one row at a time, with a separate ceiling
// on transient field and JSON allocations. Not a production admission limit.
const MAX_ENCODED_ROW_BYTES: usize = 1024 * 1024;
const MAX_ROWS: usize = 1024;

// The generation belongs to the file, not its reusable name or the receipt.
// This prototype requires descriptor attributes on the backing filesystem.
#[cfg(target_os = "linux")]
const TAIL_GENERATION: &str = "user.mez.presentation-generation";
#[cfg(target_os = "macos")]
const TAIL_GENERATION: &str = "org.mezzanine.presentation-generation";

fn tail_generation(tail: &File) -> Result<Option<[u8; 16]>> {
    #[cfg(target_os = "linux")]
    const MISSING: rustix::io::Errno = rustix::io::Errno::NODATA;
    #[cfg(target_os = "macos")]
    const MISSING: rustix::io::Errno = rustix::io::Errno::NOATTR;

    let mut generation = [0; 16];
    match rustix::fs::fgetxattr(tail, TAIL_GENERATION, &mut generation[..]) {
        Ok(16) if generation != [0; 16] => Ok(Some(generation)),
        Ok(_) => Err(TranscriptStoreError::conflict(
            "presentation tail generation is malformed",
        )),
        Err(error) if error == MISSING => Ok(None),
        Err(error) => Err(std::io::Error::from(error).into()),
    }
}

/// Called by the original writer under its conversation lease, never by a
/// recovery reader. Sync the tail before publishing evidence that names it.
fn ensure_tail_generation(tail: &File) -> Result<[u8; 16]> {
    let generation = if let Some(generation) = tail_generation(tail)? {
        generation
    } else {
        let mut generation = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut generation)?;
        if generation == [0; 16] {
            return Err(TranscriptStoreError::invalid_state(
                "presentation tail generation is empty",
            ));
        }
        rustix::fs::fsetxattr(
            tail,
            TAIL_GENERATION,
            &generation,
            rustix::fs::XattrFlags::CREATE,
        )
        .map_err(std::io::Error::from)?;
        generation
    };
    tail.sync_all()?;
    Ok(generation)
}

/// The exact encoded batch follows this header, without another encoding layer.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u8,
    conversation_id: String,
    generation: [u8; 16],
    prior_frontier: u64,
    tail_offset: u64,
    prefix_digest: [u8; 32],
    batch_digest: [u8; 32],
    batch_bytes: usize,
}

pub(super) struct AppendRecord {
    header: Header,
    batch: Vec<u8>,
}

/// A record selected within one open session directory. The lease belongs to
/// the caller; the descriptors keep the live selection check independent of
/// whether another file has since appeared at either name.
struct PublishedRecord {
    directory: File,
    file: File,
    path: PathBuf,
}

impl PublishedRecord {
    /// Publish an already checked image without overwriting an older owner.
    /// Both directory syncs are needed when the session directory is new.
    fn publish(root: &Path, directory: &Path, record: &AppendRecord) -> Result<Self> {
        let selected = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(directory)?;
        let path = directory.join("presentation-append.pending");
        let mut stage = crate::active_metadata::Stage::create(directory)?;
        stage
            .file
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        serde_json::to_writer(&mut stage.file, &record.header).map_err(|error| {
            TranscriptStoreError::invalid_state(format!(
                "presentation append record header write failed: {error}"
            ))
        })?;
        stage.file.write_all(b"\n")?;
        stage.file.write_all(&record.batch)?;
        stage.file.sync_all()?;
        check_directory_selection(directory, &selected)?;
        AgentTranscriptStore::check_selected_presentation_tail(&stage.path, &stage.file)?;
        rustix::fs::renameat_with(
            &selected,
            stage.path.file_name().ok_or_else(|| {
                TranscriptStoreError::invalid_state("presentation append stage has no filename")
            })?,
            &selected,
            "presentation-append.pending",
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(|error| {
            if error == rustix::io::Errno::EXIST {
                TranscriptStoreError::conflict("presentation append record already exists")
            } else {
                std::io::Error::from(error).into()
            }
        })?;
        selected.sync_all()?;
        File::open(root)?.sync_all()?;
        check_directory_selection(directory, &selected)?;
        AgentTranscriptStore::check_selected_presentation_tail(&path, &stage.file)?;
        Ok(Self {
            directory: selected,
            file: stage.file.try_clone()?,
            path,
        })
    }

    /// Reopen only the selected regular record, then verify its exact contents.
    fn reopen(
        directory: &Path,
        conversation_id: &str,
        tail: &File,
    ) -> Result<(Self, AppendRecord)> {
        let generation = tail_generation(tail)?.ok_or_else(|| {
            TranscriptStoreError::conflict("presentation tail has no recorded generation")
        })?;
        let selected = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(directory)?;
        let path = directory.join("presentation-append.pending");
        let file = AgentTranscriptStore::open_checked_presentation_tail(
            &path,
            OpenOptions::new().read(true),
        )?;
        let record = AppendRecord::read(BufReader::new(&file), conversation_id, generation)?;
        check_directory_selection(directory, &selected)?;
        AgentTranscriptStore::check_selected_presentation_tail(&path, &file)?;
        Ok((
            Self {
                directory: selected,
                file,
                path,
            },
            record,
        ))
    }

    /// Only the exact selected owner can retire the record. The caller must
    /// have durably settled the underlying payload before invoking this step.
    fn retire(self) -> Result<()> {
        let directory = self.path.parent().ok_or_else(|| {
            TranscriptStoreError::invalid_state("presentation append record has no parent")
        })?;
        check_directory_selection(directory, &self.directory)?;
        AgentTranscriptStore::check_selected_presentation_tail(&self.path, &self.file)?;
        rustix::fs::unlinkat(
            &self.directory,
            "presentation-append.pending",
            rustix::fs::AtFlags::empty(),
        )
        .map_err(std::io::Error::from)?;
        self.directory.sync_all()?;
        check_directory_selection(directory, &self.directory)
    }
}

fn check_directory_selection(path: &Path, directory: &File) -> Result<()> {
    let selected = fs::symlink_metadata(path)?;
    let opened = directory.metadata()?;
    if !selected.is_dir() || (selected.dev(), selected.ino()) != (opened.dev(), opened.ino()) {
        return Err(TranscriptStoreError::conflict(
            "presentation append directory selection changed",
        ));
    }
    Ok(())
}

/// Byte observation only, relative to a record already selected by the caller.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TailImage {
    Absent,
    Partial { bytes: usize },
    Complete,
    Divergent,
}

impl AppendRecord {
    /// Reads a private record with bounded header and payload allocations.
    /// The generation is provided by the destination owner, not inferred from rows.
    pub(super) fn read(
        mut source: impl BufRead,
        conversation_id: &str,
        generation: [u8; 16],
    ) -> Result<Self> {
        let mut header_bytes = Vec::new();
        (&mut source)
            .take(MAX_HEADER_BYTES + 1)
            .read_until(b'\n', &mut header_bytes)?;
        if header_bytes.len() as u64 > MAX_HEADER_BYTES || !header_bytes.ends_with(b"\n") {
            return Err(TranscriptStoreError::invalid_state(
                "invalid presentation append record header length",
            ));
        }
        let header: Header = serde_json::from_slice(&header_bytes).map_err(|error| {
            TranscriptStoreError::invalid_state(format!(
                "presentation append record header decode failed: {error}"
            ))
        })?;
        if header.version != VERSION
            || header.conversation_id != conversation_id
            || header.generation != generation
            || header.batch_bytes == 0
            || header.batch_bytes > MAX_BATCH_BYTES
            || header
                .tail_offset
                .checked_add(header.batch_bytes as u64)
                .is_none()
        {
            return Err(TranscriptStoreError::conflict(
                "presentation append record does not match the destination or bounds",
            ));
        }
        let mut batch = Vec::new();
        source
            .take(header.batch_bytes as u64 + 1)
            .read_to_end(&mut batch)?;
        if batch.len() != header.batch_bytes
            || !batch.ends_with(b"\n")
            || <[u8; 32]>::from(Sha256::digest(&batch)) != header.batch_digest
        {
            return Err(TranscriptStoreError::conflict(
                "presentation append record payload changed",
            ));
        }
        let text = std::str::from_utf8(&batch).map_err(|_| {
            TranscriptStoreError::invalid_state("presentation append record payload is not UTF-8")
        })?;
        let mut previous = header.prior_frontier;
        for (index, line) in text[..text.len() - 1].split('\n').enumerate() {
            if index >= MAX_ROWS {
                return Err(TranscriptStoreError::invalid_state(
                    "presentation append record has too many rows",
                ));
            }
            if line.len() > MAX_ENCODED_ROW_BYTES {
                return Err(TranscriptStoreError::invalid_state(
                    "presentation append record row exceeds encoded size bound",
                ));
            }
            let row = AgentPresentationEntry::decode_append_record_row(line)?;
            if row.conversation_id != conversation_id
                || previous.checked_add(1) != Some(row.sequence)
                || !AgentTranscriptStore::ordinary_index_settlement_row(&row)
            {
                return Err(TranscriptStoreError::conflict(
                    "presentation append record has foreign or unordered rows",
                ));
            }
            row.validate()?;
            previous = row.sequence;
        }
        Ok(Self { header, batch })
    }

    /// Compare the entire captured prefix and then the exact bytes issued so
    /// far. A framed row boundary is deliberately irrelevant to a partial match.
    pub(super) fn observe_tail(&self, mut tail: impl Read, length: u64) -> Result<TailImage> {
        let Some(suffix_bytes) = length.checked_sub(self.header.tail_offset) else {
            return Ok(TailImage::Divergent);
        };
        if suffix_bytes > self.batch.len() as u64 {
            return Ok(TailImage::Divergent);
        }
        let mut digest = Sha256::new();
        let mut scratch = [0; 8192];
        let mut prefix = (&mut tail).take(self.header.tail_offset);
        loop {
            let count = prefix.read(&mut scratch)?;
            if count == 0 {
                break;
            }
            digest.update(&scratch[..count]);
        }
        if prefix.limit() != 0 || <[u8; 32]>::from(digest.finalize()) != self.header.prefix_digest {
            return Ok(TailImage::Divergent);
        }
        let suffix_bytes = suffix_bytes as usize;
        for expected in self.batch[..suffix_bytes].chunks(scratch.len()) {
            let actual = &mut scratch[..expected.len()];
            match tail.read_exact(actual) {
                Ok(()) if actual == expected => {}
                Ok(()) => return Ok(TailImage::Divergent),
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(TailImage::Divergent);
                }
                Err(error) => return Err(error.into()),
            }
        }
        if tail.read(&mut scratch[..1])? != 0 {
            return Ok(TailImage::Divergent);
        }
        Ok(match suffix_bytes {
            0 => TailImage::Absent,
            length if length == self.batch.len() => TailImage::Complete,
            bytes => TailImage::Partial { bytes },
        })
    }
}
