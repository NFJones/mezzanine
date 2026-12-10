//! Same-process exclusion between automatic retention and presentation custody.
//! Keys use the resolved store path spelling, not canonical filesystem identity.
//! No claim here is durable, cross-process, or authority to replay a write.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use super::AgentTranscriptStore;
use crate::error::{Result, TranscriptStoreError};

enum Owner {
    Presentations(Vec<Registration>),
    Deletion,
}

struct Registration {
    identity: Arc<()>,
    preview: Option<Weak<()>>,
}

static OWNERS: Mutex<BTreeMap<Arc<PathBuf>, Owner>> = Mutex::new(BTreeMap::new());

/// Protects one original presentation destination until the caller releases custody.
/// The shared registry is locked only to change ownership, never for disk I/O.
#[derive(Debug)]
pub struct PresentationRetentionClaim {
    path: Arc<PathBuf>,
    // None belongs only to the store's exclusive deletion claim.
    identity: Option<Arc<()>>,
}

impl PresentationRetentionClaim {
    /// Returns the exact path protected by this claim.
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    /// Returns the path's owned allocation for the caller's custody budget.
    pub fn path_capacity(&self) -> usize {
        self.path.capacity()
    }

    /// Transfers protection from the exact live preview to the retained write.
    pub fn promote_preview(&mut self, preview: &Arc<()>) -> Result<()> {
        let mut owners = lock_owners()?;
        if let (Some(identity), Some(Owner::Presentations(rows))) =
            (&self.identity, owners.get_mut(&self.path))
            && let Some(row) = rows
                .iter_mut()
                .find(|row| Arc::ptr_eq(&row.identity, identity))
            && row
                .preview
                .as_ref()
                .is_some_and(|owner| owner.ptr_eq(&Arc::downgrade(preview)))
        {
            row.preview = None;
            return Ok(());
        }
        Err(TranscriptStoreError::conflict(
            "presentation retention preview owner changed",
        ))
    }
}

impl Drop for PresentationRetentionClaim {
    fn drop(&mut self) {
        if let Ok(mut owners) = OWNERS.lock() {
            let remove = match (&self.identity, owners.get_mut(&self.path)) {
                (Some(identity), Some(Owner::Presentations(rows))) => {
                    rows.retain(|row| !Arc::ptr_eq(&row.identity, identity));
                    rows.is_empty()
                }
                (None, Some(Owner::Deletion)) => true,
                _ => false,
            };
            if remove {
                owners.remove(&self.path);
            }
        }
    }
}

impl AgentTranscriptStore {
    /// Reserves protection before screen installation, without filesystem work.
    /// Refuses admission while automatic retention owns this exact destination.
    pub fn claim_presentation_retention(
        &self,
        conversation_id: &str,
        preview: Option<Weak<()>>,
    ) -> Result<PresentationRetentionClaim> {
        let path = Arc::new(self.presentation_path_for(conversation_id)?);
        let identity = Arc::new(());
        let mut owners = lock_owners()?;
        let owner = owners
            .entry(path.clone())
            .or_insert_with(|| Owner::Presentations(Vec::new()));
        let Owner::Presentations(rows) = owner else {
            return Err(TranscriptStoreError::conflict(
                "automatic retention is deleting the presentation destination",
            ));
        };
        rows.push(Registration {
            identity: identity.clone(),
            preview,
        });
        Ok(PresentationRetentionClaim {
            path,
            identity: Some(identity),
        })
    }
}

/// Called under the conversation lease immediately before automatic deletion.
pub(super) fn claim_deletion(path: PathBuf) -> Result<Option<PresentationRetentionClaim>> {
    let path = Arc::new(path);
    let mut owners = lock_owners()?;
    if let Some(owner) = owners.get_mut(&path) {
        let Owner::Presentations(rows) = owner else {
            return Ok(None);
        };
        // An abandoned preview cannot publish. Do not wait for another
        // runtime reservation to reclaim its row or block later retention.
        rows.retain(|row| {
            row.preview
                .as_ref()
                .is_none_or(|owner| owner.strong_count() != 0)
        });
        if !rows.is_empty() {
            return Ok(None);
        }
    }
    owners.insert(path.clone(), Owner::Deletion);
    Ok(Some(PresentationRetentionClaim {
        path,
        identity: None,
    }))
}

fn lock_owners() -> Result<std::sync::MutexGuard<'static, BTreeMap<Arc<PathBuf>, Owner>>> {
    OWNERS.lock().map_err(|_| {
        TranscriptStoreError::invalid_state("presentation retention registry poisoned")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_and_admission_exclude_each_other_only_at_the_exact_destination() {
        let store = AgentTranscriptStore::new(PathBuf::from("unused-presentation-retention-test"));
        let other_handle = AgentTranscriptStore::new(store.root().to_owned());
        let first = store
            .claim_presentation_retention("original", None)
            .unwrap();
        let second = other_handle
            .claim_presentation_retention("original", None)
            .unwrap();
        let path = first.path().to_owned();
        assert!(claim_deletion(path.clone()).unwrap().is_none());
        drop(first);
        assert!(claim_deletion(path.clone()).unwrap().is_none());
        drop(second);

        let deletion = claim_deletion(path).unwrap().unwrap();
        assert!(
            other_handle
                .claim_presentation_retention("original", None)
                .is_err()
        );
        let sibling = other_handle
            .claim_presentation_retention("sibling", None)
            .unwrap();
        drop(deletion);
        assert!(store.claim_presentation_retention("original", None).is_ok());
        assert!(claim_deletion(sibling.path().to_owned()).unwrap().is_none());
    }

    #[test]
    fn abandoned_preview_does_not_prevent_expiry_but_promoted_write_does() {
        use std::collections::BTreeSet;

        use crate::SavedSessionRetentionPolicy;
        use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

        let root = std::env::temp_dir().join(format!(
            "mez-preview-retention-{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir(&root).unwrap();
        let mut store = AgentTranscriptStore::new(root.clone());
        store
            .set_saved_session_retention_policy(SavedSessionRetentionPolicy {
                max_active_sessions: 10,
                retention_days: 1,
            })
            .unwrap();
        for conversation in ["abandoned", "promoted"] {
            store
                .append(&TranscriptEntry {
                    conversation_id: conversation.into(),
                    sequence: 1,
                    created_at_unix_seconds: 1,
                    role: TranscriptRole::User,
                    turn_id: "saved-turn".into(),
                    agent_id: "agent-%1".into(),
                    pane_id: "%1".into(),
                    content: "saved history".into(),
                })
                .unwrap();
        }
        let preview = Arc::new(());
        let abandoned = store
            .claim_presentation_retention("abandoned", Some(Arc::downgrade(&preview)))
            .unwrap();
        let mut promoted = store
            .claim_presentation_retention("promoted", Some(Arc::downgrade(&preview)))
            .unwrap();
        promoted.promote_preview(&preview).unwrap();
        let live = store
            .enforce_saved_session_retention(200_000, &BTreeSet::new())
            .unwrap();
        assert!(live.deleted_conversation_ids.is_empty());
        assert!(live.failures.is_empty());

        drop(preview);
        // Keep the abandoned row's claim handle alive, as an idle runtime
        // would before its next reservation reclaims that row's memory.
        let expired = store
            .enforce_saved_session_retention(200_000, &BTreeSet::new())
            .unwrap();
        assert_eq!(expired.deleted_conversation_ids, ["abandoned"]);
        assert!(expired.failures.is_empty());
        assert!(store.saved_session("promoted").unwrap().is_some());
        let replacement = store
            .claim_presentation_retention("abandoned", None)
            .unwrap();
        drop(abandoned);
        assert!(
            claim_deletion(replacement.path().to_owned())
                .unwrap()
                .is_none()
        );

        drop(promoted);
        let settled = store
            .enforce_saved_session_retention(200_000, &BTreeSet::new())
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(!root.exists());
        assert_eq!(settled.deleted_conversation_ids, ["promoted"]);
        assert!(settled.failures.is_empty());
    }
}
