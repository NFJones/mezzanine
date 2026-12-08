//! Reuses decoded legacy rows, never an earlier observation of the archive.

use crate::{AgentTranscriptStore, Result, TranscriptStoreError, TranscriptStoreErrorKind};
use mez_agent::TranscriptEntry;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const MAX_BYTES: usize = 256 * 1024;
const MAX_ROWS: usize = 1024;

#[derive(Clone, Default)]
pub(super) struct LegacyReplayCache(Arc<Mutex<Option<Arc<CheckedPrefix>>>>);

impl std::fmt::Debug for LegacyReplayCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LegacyReplayCache")
    }
}

struct CheckedPrefix {
    path: PathBuf,
    conversation: String,
    bytes: Vec<u8>,
    rows: Vec<TranscriptEntry>,
}

impl AgentTranscriptStore {
    /// Reads the selected archive under the existing conversation lease. Only an
    /// exact byte match qualifies cached rows; changed or short prefixes decode
    /// from the start. Handoff and accounting validation remain caller-owned.
    pub(super) fn read_cached_legacy_replay_rows(
        &self,
        conversation: &str,
    ) -> Result<Vec<TranscriptEntry>> {
        let path = self.existing_transcript_path_for(conversation)?;
        if !path.exists() {
            return Err(TranscriptStoreError::new(
                TranscriptStoreErrorKind::NotFound,
                "conversation transcript not found",
            ));
        }
        let mut file = File::open(&path)?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            let mut rows = Vec::new();
            Self::visit_validated_transcript(
                conversation,
                Cursor::new(bytes).chain(file),
                |row| rows.push(row),
            )?;
            return Ok(rows);
        }

        let cached = self.legacy_replay_cache.0.lock().ok().and_then(|cache| {
            cache
                .as_ref()
                .filter(|prefix| prefix.path == path && prefix.conversation == conversation)
                .cloned()
        });
        let (mut rows, offset) = cached
            .filter(|prefix| bytes.starts_with(&prefix.bytes))
            .map_or_else(
                || (Vec::new(), 0),
                |prefix| (prefix.rows.clone(), prefix.bytes.len()),
            );
        Self::visit_validated_transcript_suffix(
            conversation,
            &bytes[offset..],
            rows.len() as u64,
            |row| rows.push(row),
        )?;
        if offset != bytes.len() && rows.len() <= MAX_ROWS {
            let prefix = Arc::new(CheckedPrefix {
                path,
                conversation: conversation.to_owned(),
                bytes,
                rows: rows.clone(),
            });
            if let Ok(mut cache) = self.legacy_replay_cache.0.lock() {
                *cache = Some(prefix);
            }
        }
        Ok(rows)
    }
}
