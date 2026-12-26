//! Saved copies of immutable NoStore source under the existing fork generation.
//!
//! The captured model and original row proposals have no committed parent
//! identity. This worker commits the child's independent initial projection
//! while holding its target lease and rollback journal. It creates no parent
//! files, append receipt, effect queue or controller capability.

use std::os::unix::fs::DirBuilderExt;

use super::*;
use crate::TranscriptAppendBatch;

/// Noncloneable ownership of one fresh child destination. The worker selects
/// the lock without recovery; the admitted actor can initialize only that
/// store and child. Dropping the token never reads, repairs or deletes history.
#[derive(Debug)]
pub struct SubagentForkTargetLease {
    store: AgentTranscriptStore,
    target: String,
    lease: std_fs::File,
    directory: Option<std_fs::File>,
    contract_published: bool,
}

impl SubagentForkTargetLease {
    /// Compares immutable routing identity without touching the filesystem.
    pub fn matches_target(&self, store: &AgentTranscriptStore, target: &str) -> bool {
        self.store.shares_handle_identity(store) && self.target == target
    }

    /// Checks the exact captured store handle, destination and live lock.
    pub fn check_target(&self, store: &AgentTranscriptStore, target: &str) -> Result<()> {
        if !self.matches_target(store, target) {
            return Err(TranscriptStoreError::conflict(
                "fork target lease differs from its route",
            ));
        }
        self.store
            .check_acquired_conversation_lock(&self.target, &self.lease)
    }

    /// Exclusively creates the target and makes its restrictive contract
    /// durable before any recoverable initial history is admitted.
    pub fn publish_contract(
        &mut self,
        lineage: mez_agent::SubagentSessionLineage,
        actions: AllowedActionSet,
        persistent: Option<(&str, &str, mez_agent::SubagentScopeDeclaration)>,
    ) -> Result<()> {
        self.check_target(&self.store, &self.target)?;
        self.store
            .check_unowned_subagent_fork_target(&self.target, &self.lease)?;
        let persistent = persistent
            .map(|(parent, objective, scope)| -> Result<_> {
                validate_conversation_id(parent)?;
                Ok((
                    parent,
                    mez_agent::messaging::normalize_objective(objective)?,
                    scope,
                ))
            })
            .transpose()?;
        let path = self.store.session_dir_path(&self.target)?;
        std_fs::DirBuilder::new().mode(0o700).create(&path)?;
        self.directory = Some(
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&path)?,
        );
        self.check_owned_directory()?;
        self.store.save_subagent_conversation_contract_locked(
            &self.target,
            lineage,
            actions,
            persistent
                .as_ref()
                .map(|(parent, objective, scope)| (*parent, objective.as_str(), scope.clone())),
        )?;
        self.contract_published = true;
        Ok(())
    }

    /// Writes and retires the exact initial proposal without another lock or
    /// asynchronous append offer. Errors leave uncertain receipts intact.
    pub fn publish_history(&self, batch: &TranscriptAppendBatch) -> Result<()> {
        self.check_contract()?;
        if batch.conversation_id() != self.target {
            return Err(TranscriptStoreError::conflict(
                "fork history targets another conversation",
            ));
        }
        self.store
            .publish_fork_initial_receipt_locked(batch, &self.lease)
    }

    /// Writes initial model identity using the same directory ownership.
    pub fn publish_model_identity(
        &self,
        name: &str,
        selection: Option<&AgentModelProfileSelection>,
    ) -> Result<()> {
        self.check_contract()?;
        self.store
            .save_conversation_model_identity_locked(&self.target, name, selection)
    }

    /// Deletes only an owned generation with no unresolved initial append.
    /// Returns false for an untouched lease or an initial receipt left for recovery.
    pub fn compensate(&self) -> Result<bool> {
        if self.directory.is_none() {
            return Ok(false);
        }
        self.check_owned_directory()?;
        if self
            .store
            .has_unsettled_append_receipts_locked(&self.target, &self.lease)?
        {
            return Err(TranscriptStoreError::conflict(
                "fork history retained for checked recovery",
            ));
        }
        self.store.compensate_failed_fork_locked(&self.target)
    }

    /// Requalifies the lock and directory before any post-creation mutation.
    fn check_owned_directory(&self) -> Result<()> {
        self.check_target(&self.store, &self.target)?;
        let named = std_fs::symlink_metadata(self.store.session_dir_path(&self.target)?)?;
        let owned = self
            .directory
            .as_ref()
            .ok_or_else(|| TranscriptStoreError::conflict("fork target directory is not owned"))?
            .metadata()?;
        if !named.is_dir() || (named.dev(), named.ino()) != (owned.dev(), owned.ino()) {
            return Err(TranscriptStoreError::conflict(
                "fork target directory changed",
            ));
        }
        Ok(())
    }

    /// Requires a restrictive contract under this exact directory selection.
    fn check_contract(&self) -> Result<()> {
        self.check_owned_directory()?;
        if !self.contract_published {
            return Err(TranscriptStoreError::invalid_state(
                "fork target contract is not published",
            ));
        }
        Ok(())
    }
}

impl AgentTranscriptStore {
    /// Publishes the exact frozen source as a fresh saved conversation. Until
    /// completion, the existing active-delete intent owns all partial child
    /// files. Returned generation ownership fences actor adoption/compensation.
    pub fn fork_frozen_owned_cancellable(
        &self,
        source: &super::super::replay_epoch::ReplayForkSource,
        target: &str,
        created_at: u64,
        cancelled: &[&AtomicBool],
    ) -> Result<ForkPublication> {
        let check_cancelled = || {
            if cancelled.iter().any(|flag| flag.load(Ordering::Acquire)) {
                Err(TranscriptStoreError::invalid_state(
                    "saved frozen fork cancelled before adoption",
                ))
            } else {
                Ok(())
            }
        };
        check_cancelled()?;
        let batch = source.initial_batch(target, created_at)?;
        let lease = self.acquire_fork_conversation_lock(target, cancelled)?;
        self.check_fork_target_available_locked(target)?;
        if self.has_unsettled_append_receipts_locked(target, &lease)? {
            return Err(TranscriptStoreError::conflict(
                "saved fork target append ownership is unsettled",
            ));
        }
        check_cancelled()?;
        self.begin_fork_publication(target)?;
        let result: Result<ForkPublication> = (|| {
            // The original fork generation is this initial bundle's actual
            // owner. Reuse the held lane; public append APIs would relock it.
            self.reconcile_initial_projection_locked(&batch, &lease)?;
            self.verify_initial_projection_committed_locked(&batch)?;
            check_cancelled()?;
            self.complete_fork_publication(target)?;
            self.upsert_catalog_from_files(target, None)?;
            let summary = self
                .saved_session(target)?
                .map(|session| session.summary)
                .ok_or_else(|| {
                    TranscriptStoreError::invalid_state("frozen fork summary missing")
                })?;
            let directory = Arc::new(std_fs::File::open(self.session_dir_path(target)?)?);
            Ok(ForkPublication {
                summary,
                directory,
                lease: Arc::new(Mutex::new(None)),
            })
        })();
        let publication = match result {
            Ok(publication) => publication,
            Err(error) => {
                return match self.compensate_failed_fork_locked(target) {
                    Ok(_) => Err(error),
                    Err(cleanup) => Err(TranscriptStoreError::new(
                        error.kind(),
                        format!("frozen fork failed: {error}; target cleanup failed: {cleanup}",),
                    )),
                };
            }
        };
        *publication
            .lease
            .lock()
            .map_err(|_| TranscriptStoreError::invalid_state("fork lease poisoned"))? = Some(lease);
        Ok(publication)
    }

    /// Reserves a freshly allocated child ID without waiting or recovering
    /// history. Only the original ordered spawn may adopt the returned lease.
    pub fn reserve_fresh_subagent_fork_target(
        &self,
        target: &str,
    ) -> Result<SubagentForkTargetLease> {
        let lease = self.try_acquire_conversation_lock_without_recovery(target)?;
        self.check_unowned_subagent_fork_target(target, &lease)?;
        Ok(SubagentForkTargetLease {
            store: self.clone(),
            target: target.into(),
            lease,
            directory: None,
            contract_published: false,
        })
    }

    /// Checks absence without dropping or recovering the selected lane.
    fn check_unowned_subagent_fork_target(&self, target: &str, lease: &std_fs::File) -> Result<()> {
        if self.has_unsettled_append_receipts_locked(target, lease)? {
            return Err(TranscriptStoreError::conflict(
                "target conversation has unsettled append ownership",
            ));
        }
        self.check_fork_target_available_locked(target)
    }

    /// Both saved-copy publishers must prove target absence under its existing
    /// mutation lease, including names, catalog claims and recovery artifacts.
    pub(super) fn check_fork_target_available_locked(&self, target: &str) -> Result<()> {
        if self.conversation_exists(target)?
            || self.fork_target_recovery_artifacts_exist(target)?
            || (catalog::catalog_path(self).exists()
                && catalog::record_for_mutation(self, target)?.is_some())
            || self.read_named_sessions_index()?.contains_key(target)
        {
            return Err(TranscriptStoreError::conflict(
                "target conversation already exists",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay_epoch::{Phase, ReplayForkSource, ReplayMemorySource, ReplaySourceOrigin};
    use mez_agent::{
        AgentContext, ContextBlock, ContextBlockOccurrenceId, ReplayCompactionPreparation,
        ReplayConversationId, ReplayEpochContext, ReplayHeadPublication, ReplayTailPolicy,
    };

    struct Fixture {
        root: PathBuf,
        store: AgentTranscriptStore,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "mez-frozen-saved-fork-{}",
                String::from(ContextBlockOccurrenceId::allocate()),
            ));
            Self {
                store: AgentTranscriptStore::new(&root),
                root,
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std_fs::remove_dir_all(&self.root);
        }
    }

    /// Real canonical task admission keeps its current instruction protected;
    /// only the preceding neutral source can enter the supplied summary.
    fn source(headed: bool) -> ReplayForkSource {
        let mut owner = ReplayEpochContext::new(
            ReplayConversationId::new("memory-parent").unwrap(),
            AgentContext::empty(),
        )
        .unwrap();
        owner
            .append_fact("original fact", "completed original source")
            .unwrap();
        owner
            .admit_instruction_task(
                vec![ContextBlock::user_event(
                    "user prompt",
                    "current memory task",
                )],
                &[],
                &[],
                0,
            )
            .unwrap();
        let owner = if headed {
            let plan = match owner
                .prepare_compaction(ReplayTailPolicy::new(1000, 0).unwrap())
                .unwrap()
            {
                ReplayCompactionPreparation::Ready(plan) => plan,
                other => panic!("expected closed fact before current task: {other:?}"),
            };
            owner
                .prepare_compaction_publication(
                    plan,
                    ReplayHeadPublication::Summary("actual memory head".into()),
                )
                .unwrap()
                .candidate()
                .clone()
        } else {
            owner
        };
        let origin = ReplaySourceOrigin::new("memory-turn", "memory-agent", "memory-pane").unwrap();
        ReplayMemorySource::capture(&owner, None, None, Some((&origin, 0)), &[])
            .unwrap()
            .fork_source(&owner)
            .unwrap()
    }

    #[test]
    fn frozen_saved_fork_keeps_raw_and_headed_sources_independent() {
        for headed in [false, true] {
            let fixture = Fixture::new();
            let source = source(headed);
            let publication = fixture
                .store
                .fork_frozen_owned_cancellable(&source, "saved-child", 123, &[])
                .unwrap();
            publication.release_adoption_lease().unwrap();
            assert_eq!(
                fixture.store.inspect("saved-child").unwrap().len(),
                source.rows().len()
            );
            assert_eq!(
                fixture
                    .store
                    .load_replay_epoch("saved-child", AgentContext::empty())
                    .unwrap()
                    .is_some(),
                headed
            );
            assert!(!fixture.root.join("memory-parent").exists());
            assert!(
                !fixture
                    .store
                    .has_unsettled_append_receipts("saved-child")
                    .unwrap()
            );
        }
    }

    /// Every uncertain epoch phase belongs to this new target's rollback
    /// generation; it must not strand an append receipt or save the parent.
    #[test]
    fn frozen_saved_fork_faults_compensate_target_and_allow_retry() {
        for phase in [
            Phase::BeforePayloadSync,
            Phase::BeforeSourceReceiptSync,
            Phase::BeforeManifestSwap,
            Phase::AfterManifestSwap,
            Phase::BeforeRequiredMarker,
            Phase::BeforeAcknowledgment,
        ] {
            let fixture = Fixture::new();
            let source = source(true);
            fixture.store.inject_replay_epoch_fault(phase, 1, false);
            assert!(
                fixture
                    .store
                    .fork_frozen_owned_cancellable(&source, "retry-child", 123, &[])
                    .is_err(),
                "{phase:?}"
            );
            assert!(!fixture.root.join("retry-child").exists(), "{phase:?}");
            assert!(
                !fixture
                    .store
                    .fork_target_recovery_artifacts_exist("retry-child")
                    .unwrap()
            );
            assert!(
                !fixture
                    .store
                    .has_unsettled_append_receipts("retry-child")
                    .unwrap()
            );
            let retry = fixture
                .store
                .fork_frozen_owned_cancellable(&source, "retry-child", 124, &[])
                .unwrap();
            retry.release_adoption_lease().unwrap();
            assert!(
                fixture
                    .store
                    .load_replay_epoch("retry-child", AgentContext::empty())
                    .unwrap()
                    .is_some()
            );
            assert!(!fixture.root.join("memory-parent").exists());
        }
    }

    /// Exhausted immediate cleanup keeps both diagnostics and the original
    /// rollback intent. Another target remains usable; restart removes only
    /// the incomplete child, without ever persisting its NoStore parent.
    #[test]
    fn frozen_saved_fork_cleanup_failure_recovers_only_its_target() {
        let fixture = Fixture::new();
        let source = source(true);
        fixture
            .store
            .inject_replay_epoch_fault(Phase::BeforeManifestSwap, 1, false);
        fixture.store.fail_next_fork_cleanup();
        let error = fixture
            .store
            .fork_frozen_owned_cancellable(&source, "incomplete-child", 123, &[])
            .unwrap_err();
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("frozen fork failed"), "{diagnostic}");
        assert!(diagnostic.contains("target cleanup failed"), "{diagnostic}");
        assert!(
            diagnostic.contains("injected fork target cleanup failure"),
            "{diagnostic}"
        );
        assert!(fixture.root.join("incomplete-child").exists());
        assert!(
            fixture
                .store
                .saved_session("incomplete-child")
                .unwrap()
                .is_none()
        );
        let other = fixture
            .store
            .fork_frozen_owned_cancellable(&source, "independent-child", 124, &[])
            .unwrap();
        other.release_adoption_lease().unwrap();
        let path = fixture.root.join("independent-child/compaction-epoch.json");
        let before = std_fs::read(&path).unwrap();
        let reopened = AgentTranscriptStore::new(&fixture.root);
        reopened.recover_archive_transactions().unwrap();
        assert!(!fixture.root.join("incomplete-child").exists());
        assert_eq!(std_fs::read(path).unwrap(), before);
        assert!(
            reopened
                .load_replay_epoch("independent-child", AgentContext::empty())
                .unwrap()
                .is_some()
        );
        assert!(!fixture.root.join("memory-parent").exists());
    }

    #[test]
    fn frozen_saved_fork_collision_and_cancellation_preserve_owned_state() {
        let fixture = Fixture::new();
        let source = source(true);
        let cancelled = AtomicBool::new(true);
        assert!(
            fixture
                .store
                .fork_frozen_owned_cancellable(&source, "cancelled-child", 123, &[&cancelled])
                .is_err()
        );
        assert!(!fixture.root.join("cancelled-child").exists());
        assert!(
            fixture
                .store
                .fork_frozen_owned_cancellable(&source, "memory-parent", 123, &[])
                .is_err()
        );
        let first = fixture
            .store
            .fork_frozen_owned_cancellable(&source, "existing-child", 123, &[])
            .unwrap();
        first.release_adoption_lease().unwrap();
        let path = fixture.root.join("existing-child/compaction-epoch.json");
        let before = std_fs::read(&path).unwrap();
        assert!(
            fixture
                .store
                .fork_frozen_owned_cancellable(&source, "existing-child", 456, &[])
                .is_err()
        );
        assert_eq!(std_fs::read(path).unwrap(), before);
        assert!(!fixture.root.join("memory-parent").exists());
    }
}
