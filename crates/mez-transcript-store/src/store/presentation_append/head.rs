//! The original zstd file is an immutable base. Each subsequent segment is
//! named by its starting byte in the logical stream and published exactly once.
//! The head commits to their ordered digests and the exact last transfer.
//! The separate generation marker prevents a missing head reverting to legacy.

use super::super::{
    SESSION_PRESENTATION_COMPRESSED_FILE_NAME as ARCHIVE, SESSION_PRESENTATION_FILE_NAME as TAIL,
};
use super::*;
use std::io::Seek;

const HEAD: &str = "presentation.head";
const OWNER: &str = "presentation.owner";
const MAX_FRAME: u64 = 2 * MAX_BATCH_BYTES as u64;
const MAGIC: &[u8; 8] = b"MEZPRES2";
type Hash = [u8; 32];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::store) struct Head {
    store: [u8; 16],
    generation: [u8; 16],
    pub(in crate::store) sequence: u64,
    pub(in crate::store) bytes: u64,
    chain: Hash,
    last_frame: Hash,
    last_offset: u64,
    pub(in crate::store) tail_bytes: u64,
    pub(in crate::store) tail_hash: Hash,
}

pub(super) fn changed() -> TranscriptStoreError {
    TranscriptStoreError::conflict("presentation head, generation or committed bytes changed")
}

fn open(path: &Path) -> Result<File> {
    AgentTranscriptStore::open_checked_presentation_tail(path, OpenOptions::new().read(true))
}

fn fixed<const N: usize>(path: &Path) -> Result<[u8; N]> {
    let mut f = open(path)?;
    let mut bytes = [0; N];
    if f.metadata()?.len() != N as u64 {
        return Err(changed());
    }
    f.read_exact(&mut bytes)?;
    AgentTranscriptStore::check_selected_presentation_tail(path, &f)?;
    Ok(bytes)
}

fn publish(directory: &Path, name: &str, data: &[u8]) -> Result<()> {
    let mut stage = crate::active_metadata::Stage::create(directory)?;
    stage.file.write_all(data)?;
    stage.file.sync_all()?;
    AgentTranscriptStore::check_selected_presentation_tail(&stage.path, &stage.file)?;
    fs::rename(&stage.path, directory.join(name))?;
    File::open(directory)?.sync_all()?;
    AgentTranscriptStore::check_selected_presentation_tail(&directory.join(name), &stage.file)
}

pub(in crate::store) fn segment(directory: &Path, offset: u64) -> PathBuf {
    if offset == 0 {
        directory.join(ARCHIVE)
    } else {
        directory.join(format!("presentation-{offset:016x}.zst"))
    }
}

fn link(prior: Hash, offset: u64, data: &[u8]) -> Hash {
    Sha256::new()
        .chain_update(b"mez-presentation-block/2\0")
        .chain_update(prior)
        .chain_update(offset.to_le_bytes())
        .chain_update(data)
        .finalize()
        .into()
}

fn seed(cid: &str, generation: [u8; 16]) -> Hash {
    Sha256::new()
        .chain_update(MAGIC)
        .chain_update(generation)
        .chain_update(cid.as_bytes())
        .finalize()
        .into()
}

impl Head {
    // Extraction is verified against the actual destination root, not the
    // temporary directory the archive provided its files in.
    fn root(directory: &Path, cid: &str) -> Result<File> {
        let parent = directory.parent().ok_or_else(changed)?;
        let root = if parent.file_name()
            == Some(std::ffi::OsStr::new(&format!(".archive-restore-{cid}")))
        {
            parent.parent().ok_or_else(changed)?
        } else {
            parent
        };
        Ok(File::open(root)?)
    }

    /// A retry may observe either the original cut or the exact completed
    /// image if the process stopped between head publication and unlink.
    pub(super) fn prior(directory: &Path, record: &AppendRecord, tail: &File) -> Result<Self> {
        let header = &record.header;
        let cid = &header.conversation_id;
        let mut head = Self::read(directory, cid)?.ok_or_else(changed)?;
        if head.generation != header.generation {
            return Err(changed());
        }
        if head.sequence == record.last.sequence {
            head.check_tail(tail)?;
            head.sequence = header.prior_frontier;
            head.tail_bytes = header.tail_offset;
            head.tail_hash = header.prefix_digest;
        }
        if head.sequence != header.prior_frontier
            || head.tail_bytes != header.tail_offset
            || head.tail_hash != header.prefix_digest
            || Some(head.binding(cid)) != header.compressed_prefix
        {
            return Err(changed());
        }
        head.check_size(directory)?;
        Ok(head)
    }

    fn image(&self, cid: &str) -> Vec<u8> {
        let mut image = Vec::with_capacity(184);
        image.extend(MAGIC);
        image.extend(self.generation);
        image.extend(self.sequence.to_le_bytes());
        image.extend(self.bytes.to_le_bytes());
        image.extend(self.chain);
        image.extend(self.last_frame);
        image.extend(self.tail_bytes.to_le_bytes());
        image.extend(self.tail_hash);
        image.extend(self.last_offset.to_le_bytes());
        let proof = Sha256::new()
            .chain_update(self.store)
            .chain_update(seed(cid, self.generation))
            .chain_update(&image)
            .finalize();
        image.extend(proof);
        image
    }

    pub(in crate::store) fn binding(&self, cid: &str) -> CompressedPrefix {
        CompressedPrefix {
            bytes: self.bytes,
            digest: Sha256::digest(self.image(cid)).into(),
        }
    }

    pub(in crate::store) fn read(directory: &Path, cid: &str) -> Result<Option<Self>> {
        let path = directory.join(HEAD);
        let owner = directory.join(OWNER);
        if !path_present(&path)? {
            if path_present(&owner)? {
                return Err(changed());
            }
            return Ok(None);
        }
        let image = fixed::<184>(&path)?;
        let number = |offset: usize| -> Result<u64> {
            Ok(u64::from_le_bytes(
                image[offset..offset + 8]
                    .try_into()
                    .map_err(|_| changed())?,
            ))
        };
        let head = Self {
            store: tail_generation(&Self::root(directory, cid)?)?.ok_or_else(changed)?,
            generation: image[8..24].try_into().map_err(|_| changed())?,
            sequence: number(24)?,
            bytes: number(32)?,
            chain: image[40..72].try_into().map_err(|_| changed())?,
            last_frame: image[72..104].try_into().map_err(|_| changed())?,
            last_offset: number(144)?,
            tail_bytes: number(104)?,
            tail_hash: image[112..144].try_into().map_err(|_| changed())?,
        };
        if head.generation == [0; 16]
            || head.image(cid) != image
            || (path_present(&owner)? && fixed::<16>(&owner)? != head.generation)
        {
            return Err(changed());
        }
        Ok(Some(head))
    }

    fn save(&self, directory: &Path, cid: &str) -> Result<()> {
        publish(directory, HEAD, &self.image(cid))?;
        if !path_present(&directory.join(OWNER))? {
            publish(directory, OWNER, &self.generation)?;
        }
        if Self::read(directory, cid)?.as_ref() != Some(self) {
            return Err(changed());
        }
        Ok(())
    }

    fn check_size(&self, directory: &Path) -> Result<()> {
        if path_present(&segment(directory, self.bytes))? {
            return Err(changed());
        }
        if self.bytes != 0
            && open(&segment(directory, self.last_offset))?
                .metadata()?
                .len()
                != self
                    .bytes
                    .checked_sub(self.last_offset)
                    .ok_or_else(changed)?
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Only the adopted base may exceed the frame bound. No prior segment
    /// is reopened to compute a new link.
    fn extend(&mut self, file: &mut File, end: u64) -> Result<()> {
        let length = end.checked_sub(self.bytes).ok_or_else(changed)?;
        if length == 0
            || (self.bytes != 0 && length > MAX_FRAME)
            || file.metadata()?.len() != length
        {
            return Err(changed());
        }
        file.rewind()?;
        self.last_frame = hash_exact(file, length)?;
        self.last_offset = self.bytes;
        self.chain = link(self.chain, self.bytes, &self.last_frame);
        self.bytes = end;
        Ok(())
    }

    /// Readers verify the complete committed range, including an adopted
    /// legacy prefix. Any bytes beyond it need separate compaction evidence.
    pub(in crate::store) fn verify_archive(
        &self,
        directory: &Path,
        cid: &str,
        extra: bool,
    ) -> Result<()> {
        if !extra {
            self.check_size(directory)?;
        }
        if self.bytes == 0 {
            return Ok(());
        }
        let mut actual = self.clone();
        actual.bytes = 0;
        actual.chain = seed(cid, self.generation);
        while actual.bytes < self.bytes {
            let path = segment(directory, actual.bytes);
            let mut file = open(&path)?;
            let before = file.metadata()?;
            let end = actual.bytes.checked_add(before.len()).ok_or_else(changed)?;
            if end > self.bytes {
                return Err(changed());
            }
            actual.extend(&mut file, end)?;
            AgentTranscriptStore::check_selected_presentation_tail(&path, &file)?;
            if !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?) {
                return Err(changed());
            }
        }
        if actual != *self {
            return Err(changed());
        }
        Ok(())
    }

    pub(in crate::store) fn check_tail(&self, tail: &File) -> Result<()> {
        if tail_generation(tail)? != Some(self.generation)
            || tail.metadata()?.len() != self.tail_bytes
            || hash_tail(tail, self.tail_bytes)? != self.tail_hash
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Cold adoption is the only operation allowed to initialize authority
    /// from an unsealed archive. Decode one row at a time, retaining no log.
    pub(in crate::store) fn adopt(
        directory: &Path,
        cid: &str,
        tail: &File,
        prefix: &PresentationPrefixObservation,
        sequence: u64,
        migration: Option<&AgentTranscriptStore>,
    ) -> Result<Self> {
        if let Some(head) = Self::read(directory, cid)? {
            if head.sequence != sequence
                || head.tail_bytes != prefix.length
                || head.tail_hash != prefix.digest
                || tail_generation(tail)? != Some(head.generation)
            {
                return Err(changed());
            }
            head.check_size(directory)?;
            if !path_present(&directory.join(OWNER))? {
                head.save(directory, cid)?;
            }
            return Ok(head);
        }
        if migration.is_none() && path_present(&directory.join(ARCHIVE))? {
            return Err(TranscriptStoreError::conflict(
                "compressed presentation requires lifecycle preparation",
            ));
        }
        let generation = ensure_tail_generation(tail)?;
        let mut head = Self {
            store: ensure_tail_generation(&Self::root(directory, cid)?)?,
            generation,
            sequence,
            bytes: 0,
            chain: seed(cid, generation),
            last_frame: [0; 32],
            last_offset: 0,
            tail_bytes: prefix.length,
            tail_hash: prefix.digest,
        };
        let path = directory.join(ARCHIVE);
        if path_present(&path)? {
            let mut file = open(&path)?;
            let before = file.metadata()?;
            let mut reader = BufReader::new(zstd::stream::read::Decoder::new(&file)?);
            let mut line = String::new();
            let mut maximum = prefix.sequence;
            while (&mut reader)
                .take(MAX_BATCH_BYTES as u64 + 1)
                .read_line(&mut line)?
                != 0
            {
                if !line.ends_with('\n') {
                    return Err(changed());
                }
                if !line.trim().is_empty() {
                    let row = AgentPresentationEntry::decode(line.trim_end_matches(['\r', '\n']))?;
                    if row.conversation_id != cid {
                        return Err(changed());
                    }
                    maximum = maximum.max(row.sequence);
                }
                line.clear();
            }
            drop(reader);
            if maximum < sequence {
                return Err(changed());
            }
            head.sequence = maximum;
            head.extend(&mut file, before.len())?;
            AgentTranscriptStore::check_selected_presentation_tail(&path, &file)?;
            if !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?) {
                return Err(changed());
            }
        } else if sequence != prefix.sequence {
            return Err(changed());
        }
        head.check_tail(tail)?;
        if let Some(store) = migration {
            match store.read_bounded_presentation_index(cid)? {
                Some((n, true)) if n == head.sequence => (),
                Some((_, true)) => return Err(changed()),
                _ => store.write_presentation_index(cid, head.sequence)?,
            }
        }
        head.save(directory, cid)?;
        Ok(head)
    }

    fn check_index(&self, directory: &Path) -> Result<()> {
        let expected = format!(
            "{}\t{}\n",
            super::super::PRESENTATION_INDEX_VERSION,
            self.sequence
        );
        let mut actual = Vec::new();
        open(&directory.join(super::super::SESSION_PRESENTATION_INDEX_FILE_NAME))?
            .take(129)
            .read_to_end(&mut actual)?;
        if actual != expected.as_bytes() {
            return Err(changed());
        }
        Ok(())
    }

    /// Only archive extraction may restore descriptor attributes omitted by
    /// tar, and only after verifying the original head and both byte images.
    pub(in crate::store) fn restored(directory: &Path, cid: &str) -> Result<()> {
        let Some(head) = Self::read(directory, cid)? else {
            return Ok(());
        };
        head.verify_archive(directory, cid, false)?;
        head.check_index(directory)?;
        let tail = open(&directory.join(TAIL))?;
        if hash_tail(&tail, head.tail_bytes)? != head.tail_hash {
            return Err(changed());
        }
        if tail_generation(&tail)?.is_none() {
            rustix::fs::fsetxattr(
                &tail,
                TAIL_GENERATION,
                &head.generation,
                rustix::fs::XattrFlags::CREATE,
            )
            .map_err(std::io::Error::from)?;
            tail.sync_all()?;
        }
        head.check_tail(&tail)
    }

    /// A read can encounter either side of frame publication. The old head
    /// still owns all the cleartext, or the new one owns the frame and only
    /// the proven overlap may remain on the original descriptor.
    pub(in crate::store) fn verify_read(
        directory: &Path,
        cid: &str,
        witness: Option<&super::super::PresentationCompactionWitness>,
    ) -> Result<()> {
        if let Some(head) = Self::read(directory, cid)? {
            head.verify_archive(directory, cid, witness.is_some())?;
        }
        Self::verify_active(directory, cid, witness)
    }

    pub(super) fn verify_active(
        directory: &Path,
        cid: &str,
        witness: Option<&super::super::PresentationCompactionWitness>,
    ) -> Result<()> {
        let Some(head) = Self::read(directory, cid)? else {
            return Ok(());
        };
        let path = directory.join(TAIL);
        let tail = open(&path)?;
        if tail_generation(&tail)? != Some(head.generation) {
            return Err(changed());
        }
        if witness.is_none() {
            head.check_size(directory)?;
        }
        let pending = path_present(&directory.join("presentation-append.pending"))?;
        if !pending && head.sequence != 0 {
            head.check_index(directory)?;
        }
        if let Some(w) = witness {
            if pending || w.frame_length > MAX_FRAME || w.source_bytes > MAX_BATCH_BYTES as u64 {
                return Err(changed());
            }
            let end = w.frame_end().ok_or_else(changed)?;
            let archive = segment(directory, w.frame_offset);
            let len = if path_present(&archive)? {
                open(&archive)?.metadata()?.len()
            } else {
                0
            };
            if len > w.frame_length {
                return Err(changed());
            }
            if head.bytes == w.frame_offset {
                head.check_tail(&tail)?;
                if w.source_bytes != head.tail_bytes || w.source_digest != hex(head.tail_hash) {
                    return Err(changed());
                }
                if len == w.frame_length {
                    let frame = open(&archive)?;
                    let decoded = zstd::stream::read::Decoder::new(frame.take(w.frame_length))?;
                    if hash_exact(decoded, w.source_bytes)? != head.tail_hash {
                        return Err(changed());
                    }
                }
            } else if head.bytes == end
                && len == w.frame_length
                && head.tail_bytes == 0
                && head.last_offset == w.frame_offset
            {
                let frame = open(&archive)?;
                if hash_exact(&frame, len)? != head.last_frame {
                    return Err(changed());
                }
                (&frame).rewind()?;
                let decoded = zstd::stream::read::Decoder::new(frame)?;
                if hex(hash_exact(decoded, w.source_bytes)?) != w.source_digest {
                    return Err(changed());
                }
                if tail.metadata()?.len() != 0
                    && hex(hash_tail(&tail, w.source_bytes)?) != w.source_digest
                {
                    return Err(changed());
                }
            } else {
                return Err(changed());
            }
        } else if pending {
            // Diagnostic inspection may show a fully written, unacknowledged
            // batch. Reconstruction has its own stricter pending-owner fence.
            let (_, record) = PublishedRecord::reopen(directory, cid, &tail)?;
            Self::prior(directory, &record, &tail)?;
            let mut input = &tail;
            input.rewind()?;
            if record.observe_tail(input, tail.metadata()?.len())? != TailImage::Complete {
                return Err(changed());
            }
        } else {
            head.check_tail(&tail)?;
        }
        AgentTranscriptStore::check_selected_presentation_tail(&path, &tail)
    }

    /// Stream only the image owned by this head. Pin both descriptors before
    /// verification and reject movement during decoding (catalog import cannot
    /// take a conversation lock under the catalog lock). Callers keep results
    /// private until this returns successfully.
    pub(in crate::store) fn visit(
        directory: &Path,
        cid: &str,
        witness: Option<&super::super::PresentationCompactionWitness>,
        mut visit: impl FnMut(AgentPresentationEntry),
    ) -> Result<bool> {
        let Some(head) = Self::read(directory, cid)? else {
            return Ok(false);
        };
        let tail_path = directory.join(TAIL);
        let tail = open(&tail_path)?;
        let before = tail.metadata()?;
        Self::verify_active(directory, cid, witness)?;
        let mut consume = |input: &mut dyn BufRead| -> Result<()> {
            let mut line = String::new();
            while (&mut *input)
                .take(MAX_BATCH_BYTES as u64 + 1)
                .read_line(&mut line)?
                != 0
            {
                if !line.ends_with('\n') {
                    return Err(changed());
                }
                if !line.trim().is_empty() {
                    let row = AgentPresentationEntry::decode(line.trim_end_matches(['\r', '\n']))?;
                    if row.conversation_id != cid {
                        return Err(changed());
                    }
                    visit(row);
                }
                line.clear();
            }
            Ok(())
        };
        let mut actual = head.clone();
        actual.bytes = 0;
        actual.chain = seed(cid, head.generation);
        while actual.bytes < head.bytes {
            let path = segment(directory, actual.bytes);
            let mut file = open(&path)?;
            let initial = file.metadata()?;
            let end = actual
                .bytes
                .checked_add(initial.len())
                .ok_or_else(changed)?;
            if end > head.bytes {
                return Err(changed());
            }
            actual.extend(&mut file, end)?;
            file.rewind()?;
            let decoder = zstd::stream::read::Decoder::new((&file).take(initial.len()))?;
            consume(&mut BufReader::new(decoder))?;
            AgentTranscriptStore::check_selected_presentation_tail(&path, &file)?;
            if !crate::prefix_seal::raw_observation_unchanged(&initial, &file.metadata()?) {
                return Err(changed());
            }
        }
        if actual != head {
            return Err(changed());
        }
        if witness.is_none() || head.tail_bytes != 0 {
            consume(&mut BufReader::new(&tail))?;
        }
        AgentTranscriptStore::check_selected_presentation_tail(&tail_path, &tail)?;
        if !crate::prefix_seal::raw_observation_unchanged(&before, &tail.metadata()?)
            || Self::read(directory, cid)?.as_ref() != Some(&head)
        {
            return Err(changed());
        }
        Ok(true)
    }

    /// Under the lease, complete exactly the recorded full-tail transfer.
    /// A partial frame can be removed only beyond an intact committed head.
    pub(in crate::store) fn recover_frame(
        &self,
        directory: &Path,
        cid: &str,
        w: &super::super::PresentationCompactionWitness,
    ) -> Result<()> {
        Self::verify_active(directory, cid, Some(w))?;
        let archive = segment(directory, w.frame_offset);
        if !path_present(&archive)? {
            return Ok(());
        }
        let file = open(&archive)?;
        let len = file.metadata()?.len();
        AgentTranscriptStore::check_selected_presentation_tail(&archive, &file)?;
        if len < w.frame_length {
            if self.bytes != w.frame_offset {
                return Err(changed());
            }
            fs::remove_file(&archive)?;
            File::open(directory)?.sync_all()?;
            return Ok(());
        } else {
            file.sync_all()?;
            File::open(directory)?.sync_all()?;
            self.compacted(directory, cid, w)?;
            let path = directory.join(TAIL);
            let tail = AgentTranscriptStore::open_checked_presentation_tail(
                &path,
                OpenOptions::new().read(true).write(true),
            )?;
            if tail_generation(&tail)? != Some(self.generation) {
                return Err(changed());
            }
            if tail.metadata()?.len() != 0 {
                if hex(hash_tail(&tail, w.source_bytes)?) != w.source_digest {
                    return Err(changed());
                }
                AgentTranscriptStore::check_selected_presentation_tail(&path, &tail)?;
                tail.set_len(0)?;
            }
            tail.sync_all()?;
            AgentTranscriptStore::check_selected_presentation_tail(&path, &tail)?;
        }
        AgentTranscriptStore::check_selected_presentation_tail(&archive, &file)
    }

    pub(in crate::store) fn compacted(
        &self,
        directory: &Path,
        cid: &str,
        witness: &super::super::PresentationCompactionWitness,
    ) -> Result<()> {
        let end = witness.frame_end().ok_or_else(changed)?;
        let path = segment(directory, witness.frame_offset);
        let mut file = open(&path)?;
        if witness.frame_length > MAX_FRAME
            || file.metadata()?.len() != witness.frame_length
            || Self::read(directory, cid)?.as_ref() != Some(self)
        {
            return Err(changed());
        }
        if self.bytes == end && self.tail_bytes == 0 {
            return Self::verify_active(directory, cid, Some(witness));
        }
        if self.bytes != witness.frame_offset || self.tail_bytes != witness.source_bytes {
            return Err(changed());
        }
        let before = file.metadata()?;
        let decoded = zstd::stream::read::Decoder::new((&mut file).take(witness.frame_length))?;
        if hash_exact(decoded, self.tail_bytes)? != self.tail_hash {
            return Err(changed());
        }
        let mut next = self.clone();
        next.extend(&mut file, end)?;
        next.tail_bytes = 0;
        next.tail_hash = Sha256::digest([]).into();
        AgentTranscriptStore::check_selected_presentation_tail(&path, &file)?;
        if !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?) {
            return Err(changed());
        }
        next.save(directory, cid)
    }
}

impl PublishedRecord {
    /// Reread the actual synced descriptor and the original record, not the
    /// writer's intended byte count. Only then can the head retire the intent.
    pub(in crate::store) fn commit_head(&self, tail: &File, sequence: u64) -> Result<()> {
        let directory = self.path.parent().ok_or_else(changed)?;
        let cid = &self.header.conversation_id;
        check_directory_selection(directory, &self.directory)?;
        AgentTranscriptStore::check_selected_presentation_tail(&self.path, &self.file)?;
        let (_, record) = Self::reopen(directory, cid, tail)?;
        if record.header != self.header || record.last.sequence != sequence {
            return Err(changed());
        }
        let prior = Head::prior(directory, &record, tail)?;
        let mut input = tail;
        input.rewind()?;
        let before = tail.metadata()?;
        if record.observe_tail(input, before.len())? != TailImage::Complete {
            return Err(changed());
        }
        AgentTranscriptStore::check_selected_presentation_tail(&directory.join(TAIL), tail)?;
        let mut next = prior.clone();
        next.sequence = sequence;
        next.tail_bytes = before.len();
        next.tail_hash = hash_tail(tail, next.tail_bytes)?;
        let current = Head::read(directory, cid)?.ok_or_else(changed)?;
        if (current != prior && current != next)
            || !crate::prefix_seal::raw_observation_unchanged(&before, &tail.metadata()?)
        {
            return Err(changed());
        }
        next.save(directory, cid)?;
        next.check_tail(tail)
    }
}

/// Only the archive restore owner may restore the descriptor generation.
pub(crate) fn restore_presentation_generation(directory: &Path, cid: &str) -> Result<()> {
    Head::restored(directory, cid)
}

impl AgentTranscriptStore {
    /// Only startup, explicit resume and fork preparation may scan a legacy
    /// compressed stream. The caller already owns the conversation lease.
    pub(crate) fn prepare_legacy_presentation_locked(&self, cid: &str) -> Result<()> {
        if !self.recorded_presentation {
            return Ok(());
        }
        self.check_presentation_root()?;
        let directory = self.session_dir_for(cid)?;
        if Head::read(&directory, cid)?.is_some() {
            return Ok(());
        }
        self.require_no_pending_presentation_append_locked(cid)?;
        // The first legacy witness can predate the archive name itself.
        if path_present(&self.presentation_compaction_witness_path_for(cid)?)? {
            if self.read_presentation_compaction_witness(cid)?.is_none() {
                return Err(changed());
            }
            self.recover_presentation_compaction(cid)?;
        }
        if !path_present(&directory.join(ARCHIVE))? {
            return Ok(());
        }
        let path = directory.join(TAIL);
        let prefix =
            Self::observe_recorded_presentation_prefix(&path, cid, MAX_BATCH_BYTES as u64)?;
        let file = Self::open_presentation_tail_for_append(&path)?;
        let indexed = self.read_bounded_presentation_index(cid)?;
        let frontier = indexed.map_or(0, |(n, _)| n).max(prefix.sequence);
        Head::adopt(&directory, cid, &file, &prefix, frontier, Some(self))?;
        Ok(())
    }

    pub(in crate::store) fn check_presentation_head_tail(&self, cid: &str) -> Result<()> {
        let directory = self.session_dir_for(cid)?;
        if let Some(head) = Head::read(&directory, cid)? {
            head.check_size(&directory)?;
            head.check_tail(&open(&directory.join(TAIL))?)?;
            if self.read_bounded_presentation_index(cid)? != Some((head.sequence, true)) {
                return Err(changed());
            }
        }
        Ok(())
    }

    /// An explicit sequence or a special receipt remains its own logical
    /// owner. Only record its physical transfer on an already sealed log.
    pub(in crate::store) fn record_nonordinary_transfer(
        &self,
        cid: &str,
        tail: &File,
        frontier: u64,
        bytes: &[u8],
    ) -> Result<Option<PublishedRecord>> {
        let Some(head) = Head::read(&self.session_dir_for(cid)?, cid)? else {
            return Ok(None);
        };
        self.publish_presentation_append_record(
            cid,
            tail,
            head.tail_bytes,
            head.tail_hash,
            frontier,
            bytes,
            3,
        )
        .map(Some)
    }
}

fn hex(hash: Hash) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_tail(tail: &File, len: u64) -> Result<Hash> {
    let mut input = tail;
    input.rewind()?;
    hash_exact(input, len)
}

fn hash_exact(mut input: impl Read, mut len: u64) -> Result<Hash> {
    let mut hash = Sha256::new();
    let mut buf = [0; 8192];
    while len != 0 {
        let n = len.min(buf.len() as u64) as usize;
        input.read_exact(&mut buf[..n])?;
        hash.update(&buf[..n]);
        len -= n as u64;
    }
    if input.read(&mut buf[..1])? != 0 {
        return Err(changed());
    }
    Ok(hash.finalize().into())
}
