//! A single in-flight ordinary proposal per converted conversation. The
//! receipt owns the rows and accounting; this witness owns only the original
//! physical cut and canonical bytes. Never truncate an ambiguous tail.

use super::*;

pub(super) fn intent(db: &Connection) -> Result<Option<(Hash, String)>> {
    Ok(db
        .query_row(
            "SELECT proof, receipt FROM raw_suffix WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

pub(super) fn proof<'a>(
    cut: &Cut,
    owner: &str,
    entries: impl IntoIterator<Item = &'a TranscriptEntry>,
) -> Result<Hash> {
    let mut digest = Sha256::new()
        .chain_update(b"mez-raw-suffix/1\0")
        .chain_update(cut.proof())
        .chain_update(owner.as_bytes())
        .chain_update([0]);
    for row in entries {
        digest.update(encode_transcript_entry(row)?.as_bytes());
        digest.update(b"\n");
    }
    Ok(digest.finalize().into())
}

/// Compare every existing byte to the original proposal, even when the
/// interruption split a UTF-8 character. Return only a count of matched bytes.
pub(super) fn check<'a>(
    cut: &Cut,
    file: &File,
    entries: impl IntoIterator<Item = &'a TranscriptEntry> + Clone,
    owner: &str,
    expected: Hash,
) -> Result<u64> {
    if proof(cut, owner, entries.clone())? != expected {
        return Err(conflict());
    }
    let before = file.metadata()?;
    let mut offset = cut.end;
    let mut next = cut.count.checked_add(1).ok_or_else(conflict)?;
    for entry in entries.into_iter().filter(|row| row.sequence > cut.count) {
        if entry.sequence != next {
            return Err(conflict());
        }
        next = next.checked_add(1).ok_or_else(conflict)?;
        let mut encoded = encode_transcript_entry(entry)?.into_bytes();
        encoded.push(b'\n');
        let size = before
            .len()
            .checked_sub(offset)
            .ok_or_else(conflict)?
            .min(encoded.len() as u64) as usize;
        let mut actual = vec![0; size];
        file.read_exact_at(&mut actual, offset)?;
        if actual != encoded[..size] {
            return Err(conflict());
        }
        offset += size as u64;
    }
    if offset != before.len()
        || !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?)
    {
        return Err(conflict());
    }
    Ok(offset - cut.end)
}

impl AgentTranscriptStore {
    /// This slice contains only the unaccounted suffix of a single validated
    /// receipt. Stream one frame at a time, including on large-record retry.
    /// Never overwrite bytes that the previous writer might have committed.
    pub(in crate::store) fn write_sealed_suffix(
        &self,
        rows: &[&TranscriptEntry],
        file: &mut File,
        mut present: u64,
        check_owner: impl Fn() -> Result<()>,
    ) -> Result<usize> {
        let mut written = 0usize;
        let initial = file.metadata()?.len();
        for row in rows {
            check_owner()?;
            let mut encoded = encode_transcript_entry(row)?.into_bytes();
            encoded.push(b'\n');
            let skip = present.min(encoded.len() as u64) as usize;
            present -= skip as u64;
            file.write_all(&encoded[skip..])?;
            written = written
                .checked_add(encoded.len() - skip)
                .ok_or_else(conflict)?;
            #[cfg(any(test, feature = "test-support"))]
            if self
                .fail_transcript_append_after_first
                .swap(false, Ordering::SeqCst)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "injected transcript append failure after first commit",
                )
                .into());
            }
        }
        if present != 0 || initial.checked_add(written as u64) != Some(file.metadata()?.len()) {
            return Err(conflict());
        }
        check_owner()?;
        #[cfg(any(test, feature = "test-support"))]
        if self
            .fail_transcript_append_before_sync
            .swap(false, Ordering::SeqCst)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "injected transcript append failure before sync",
            )
            .into());
        }
        file.sync_all()?;
        #[cfg(test)]
        WORK.with_borrow_mut(|w| w.syncs += 1);
        file.set_permissions(std_fs::Permissions::from_mode(0o600))?;
        #[cfg(any(test, feature = "test-support"))]
        if self
            .fail_transcript_append_before_summary
            .swap(false, Ordering::SeqCst)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "injected transcript append failure before summary",
            )
            .into());
        }
        for row in rows {
            check_owner()?;
            self.update_summary_after_append(row)?;
        }
        Ok(written)
    }

    pub(crate) fn sealed_suffix_owner(&self, cid: &str) -> Result<Option<String>> {
        let Some(db) = open(&self.session_dir_for(cid)?)? else {
            return Ok(None);
        };
        Ok(intent(&db)?.map(|(_, owner)| owner))
    }

    /// Preflight all committed claims and the retained physical suffix before
    /// global recovery can mutate even an unrelated conversation.
    pub(crate) fn preflight_sealed_suffix<'a>(
        &self,
        cid: &str,
        proposals: impl Iterator<Item = (String, &'a [TranscriptEntry])>,
    ) -> Result<Option<(u64, String, u64)>> {
        let directory = self.session_dir_for(cid)?;
        let Some(db) = open(&directory)? else {
            return Ok(None);
        };
        let Some((expected, owner)) = intent(&db)? else {
            return Ok(None);
        };
        let file = verified_file(&directory, cid, true)?.ok_or_else(conflict)?;
        let cut = Cut::read(&db, cid, &directory, &file)?;
        let mut published = None;
        for (id, entries) in proposals {
            if !cut.verify_span(&db, &file, cid, entries.iter())? {
                return Err(conflict());
            }
            if id == owner {
                let mut present = check(&cut, &file, entries, &owner, expected)?;
                let mut complete = cut.count;
                for row in entries.iter().filter(|row| row.sequence > cut.count) {
                    let bytes = encode_transcript_entry(row)?.len() as u64 + 1;
                    let Some(remaining) = present.checked_sub(bytes) else {
                        break;
                    };
                    present = remaining;
                    complete = row.sequence;
                }
                published = Some(complete);
            }
        }
        published
            .map(|complete| Some((cut.count, owner, complete)))
            .ok_or_else(conflict)
    }

    /// Runs only after durable journal admission with the conversation lease
    /// held. A competing proposal may never overwrite the in-flight witness.
    pub(crate) fn arm_sealed_suffix(
        &self,
        batch: &crate::TranscriptAppendBatch,
        extension: &ValidatedRawExtension,
        receipt: &str,
    ) -> Result<u64> {
        let Some(cut) = &extension.source.cut else {
            return Ok(0);
        };
        let entries = batch.entries();
        if entries.last().is_none_or(|last| last.sequence <= cut.count) {
            return Ok(0);
        }
        let cid = batch.conversation_id();
        if batch.first_sequence() > cut.count.saturating_add(1) {
            return Err(conflict());
        }
        let db = self.open_row_origins_locked(cid)?;
        let file = &extension.source.file;
        if Cut::read(&db, cid, &self.session_dir_for(cid)?, file)? != *cut {
            return Err(conflict());
        }
        let expected = proof(cut, receipt, entries)?;
        if let Some((previous, id)) = intent(&db)? {
            if previous != expected || id != receipt {
                return Err(conflict());
            }
        } else {
            if file.metadata()?.len() != cut.end {
                return Err(conflict());
            }
            db.execute(
                "INSERT INTO raw_suffix VALUES (1,?1,?2)",
                params![expected, receipt],
            )?;
        }
        check(cut, file, entries, receipt, expected)
    }
}
