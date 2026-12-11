//! Reuses header parsing, never an earlier observation of durable replay source.

use super::Envelope;
use std::sync::{Arc, Mutex};

// Limit both the number and encoded size of retained decoded headers. Larger
// manifests still take the ordinary checked read path.
const MAX_CACHED_HEADER_BYTES: usize = 64 * 1024;

#[derive(Clone, Default)]
pub(crate) struct ReplayHeaderCache(Arc<Mutex<Option<CachedHeader>>>);

struct CachedHeader {
    bytes: Vec<u8>,
    envelope: Arc<Envelope>,
}

impl std::fmt::Debug for ReplayHeaderCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ReplayHeaderCache")
    }
}

impl ReplayHeaderCache {
    pub(super) fn get(&self, conversation: &str, bytes: &[u8]) -> Option<Arc<Envelope>> {
        let cache = self.0.lock().ok()?;
        let entry = cache.as_ref()?;
        (entry.envelope.manifest.conversation_id == conversation && entry.bytes == bytes)
            .then(|| Arc::clone(&entry.envelope))
    }

    /// Called only after the exact bytes have passed typed header validation.
    pub(super) fn retain(&self, bytes: Vec<u8>, envelope: &Arc<Envelope>) {
        if bytes.len() <= MAX_CACHED_HEADER_BYTES
            && let Ok(mut cache) = self.0.lock()
        {
            *cache = Some(CachedHeader {
                bytes,
                envelope: Arc::clone(envelope),
            });
        }
    }
}
