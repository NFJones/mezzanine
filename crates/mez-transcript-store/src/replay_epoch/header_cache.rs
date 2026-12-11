//! Reuses validated header metadata, never an earlier observation of durable replay source.

use super::{Envelope, Payload};
use std::sync::{Arc, Mutex};

// Limit both the number and encoded size of retained decoded headers. Larger
// manifests still take the ordinary checked read path.
const MAX_CACHED_HEADER_BYTES: usize = 64 * 1024;

#[derive(Clone, Default)]
pub(crate) struct ReplayHeaderCache(Arc<Mutex<Option<CachedHeader>>>);

struct CachedHeader {
    bytes: Vec<u8>,
    header: Arc<CheckedHeader>,
}

/// A validated typed header and reference derived from its canonical encoding.
/// The reference does not certify that the physical receipt exists or matches.
pub(super) struct CheckedHeader {
    pub(super) envelope: Envelope,
    pub(super) receipt: Payload,
}

impl std::fmt::Debug for ReplayHeaderCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ReplayHeaderCache")
    }
}

impl ReplayHeaderCache {
    pub(super) fn get(&self, conversation: &str, bytes: &[u8]) -> Option<Arc<CheckedHeader>> {
        let cache = self.0.lock().ok()?;
        let entry = cache.as_ref()?;
        (entry.header.envelope.manifest.conversation_id == conversation && entry.bytes == bytes)
            .then(|| Arc::clone(&entry.header))
    }

    /// Called only after the exact bytes have passed typed header validation.
    pub(super) fn retain(&self, bytes: Vec<u8>, header: &Arc<CheckedHeader>) {
        if bytes.len() <= MAX_CACHED_HEADER_BYTES
            && let Ok(mut cache) = self.0.lock()
        {
            *cache = Some(CachedHeader {
                bytes,
                header: Arc::clone(header),
            });
        }
    }
}
