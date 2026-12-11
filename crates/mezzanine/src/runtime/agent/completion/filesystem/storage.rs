//! Qualified joined archive-prefix facts under original filesystem ownership.
//!
//! Source admission is logical; only the actual registered verifier's retained
//! join may add physical source evidence. Saved source remains freshness-fenced;
//! original no-save policy is explicit. Old-source errors remain attributable
//! after source replacement. This gate neither retires a native producer nor
//! grants continuation, epoch publication or permanent storage retention.

use super::*;
use crate::runtime::agent::RuntimeTranscriptPrefixReceipt;

/// Actual actor observation; refusal is neither a seal nor transfer authority.
pub(crate) enum NativeFilesystemArchiveObservation {
    Pending,
    Settled(NativeFilesystemArchiveSettlement),
    RetainedPrefixMismatch(MezError),
}

impl NativeFilesystemArchiveObservation {
    /// Non-joined callers cannot treat this disposition as a producer handoff.
    pub(crate) fn into_settlement(self) -> Result<Option<NativeFilesystemArchiveSettlement>> {
        match self {
            Self::Pending => Ok(None),
            Self::Settled(settlement) => Ok(Some(settlement)),
            Self::RetainedPrefixMismatch(error) => Err(error),
        }
    }
}

/// Distinct physical fact versus intentional absence of storage obligation.
#[derive(Clone)]
enum ArchiveStorageDestination {
    /// Original exact verifier proved read/sync and its actual join was observed.
    Saved(RuntimeTranscriptPrefixReceipt),
    /// Only original no-save policy is accepted; no sync or join is fabricated.
    NoPersistence,
}

/// Opaque storage gate; raw/source/producer transfer remains separately required.
#[derive(Clone)]
pub(crate) struct NativeFilesystemArchiveSettlement {
    source: NativeFilesystemArchiveAcceptance,
    destination: ArchiveStorageDestination,
}

impl std::fmt::Debug for NativeFilesystemArchiveSettlement {
    /// Does not expose source, paths, bytes, digests, private errors or addresses.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("NativeFilesystemArchiveSettlement")
    }
}

impl NativeFilesystemArchiveSettlement {
    /// Original checked source used by exact producer-transfer validation.
    pub(super) fn source(&self) -> &NativeFilesystemArchiveAcceptance {
        &self.source
    }

    /// Matches actual original source and physical receipt allocations, or
    /// explicit original no-save policy. Matching path/count metadata is insufficient.
    pub(super) fn same_storage(&self, other: &Self) -> bool {
        self.source.same_source(&other.source)
            && match (&self.destination, &other.destination) {
                (
                    ArchiveStorageDestination::Saved(left),
                    ArchiveStorageDestination::Saved(right),
                ) => left == right,
                (
                    ArchiveStorageDestination::NoPersistence,
                    ArchiveStorageDestination::NoPersistence,
                ) => true,
                _ => false,
            }
    }
}

impl RuntimeSessionService {
    /// Observes actual root-held verification, never a caller result bit. Old
    /// verification errors retain original attribution; success additionally
    /// requires the exact current canonical source and original destination.
    #[cfg(test)]
    pub(crate) fn observe_native_filesystem_archive_storage(
        &mut self,
        source: &NativeFilesystemArchiveAcceptance,
    ) -> Result<Option<NativeFilesystemArchiveSettlement>> {
        self.classify_native_filesystem_archive_storage(source)?
            .into_settlement()
    }

    pub(crate) fn classify_native_filesystem_archive_storage(
        &mut self,
        source: &NativeFilesystemArchiveAcceptance,
    ) -> Result<NativeFilesystemArchiveObservation> {
        use NativeFilesystemArchiveObservation::{Pending, RetainedPrefixMismatch, Settled};
        let key = self.filesystem_completion_key(source.attempt())?;
        let producer = self.retained_native_filesystem_producer(source.attempt());
        let physical = if let Some(producer) = &producer {
            producer
                .archive_worker()?
                .filter(|(original, _)| original.same_source(source))
                .map(|(_, receipt)| receipt)
        } else {
            None
        };
        if let Some(receipt) = &physical
            && let Some(Err(error)) = receipt.observed()
        {
            if error.is_verified_transcript_prefix_mismatch()
                && source.physical_receipt()?.as_ref() == Some(receipt)
                && producer.as_ref().is_some_and(|producer| {
                    source.producer_is(producer)
                        && producer.joined_outcome().is_some_and(|joined| {
                            self.retained_native_filesystem_outcome(source.attempt())
                                .is_some_and(|retained| Arc::ptr_eq(&joined, &retained))
                        })
                })
            {
                let settlements = &mut self.agent.completion_settlements;
                if let Some(owner) = settlements.filesystem.get_mut(&key)
                    && owner.archive_storage.is_none()
                    && owner
                        .archive_source
                        .as_ref()
                        .is_some_and(|original| original.same_source(source))
                    && let Some(group) = settlements.groups.get(&key.0)
                    && group.group == owner.owner.group
                    && group.issued.contains(&(key.1.clone(), key.2.clone()))
                    && group
                        .context_committed
                        .contains(&(key.1.clone(), key.2.clone()))
                {
                    if let Some(first) = owner.failure.as_deref()
                        && first.is_verified_transcript_prefix_mismatch()
                        && group.primary_failure.as_ref().is_some_and(|failure| {
                            failure.stage == "filesystem_archive_prefix_mismatch"
                                && failure.action_id.as_deref() == Some(key.1.as_str())
                                && failure.attempt.as_deref() == Some(key.2.as_str())
                        })
                    {
                        return Ok(RetainedPrefixMismatch(first.clone()));
                    }
                    if owner.failure.is_none() && group.primary_failure.is_none() {
                        owner.failure = Some(Box::new(error.clone()));
                        self.record_local_filesystem_archive_mismatch(&key, &error);
                        return Ok(RetainedPrefixMismatch(error));
                    }
                }
            }
            self.fail_filesystem_completion(source.attempt(), &error);
            let first = self
                .agent
                .completion_settlements
                .filesystem
                .get(&key)
                .and_then(|receipt| receipt.failure.as_ref())
                .map(|error| (**error).clone())
                .unwrap_or(error);
            return Err(first);
        }
        if !self.native_filesystem_archive_acceptance_is_current(source) {
            return Ok(Pending);
        }
        let destination = match source.physical_receipt()? {
            None => ArchiveStorageDestination::NoPersistence,
            Some(expected) => {
                let Some(actual) = physical else {
                    return Ok(Pending);
                };
                if actual != expected || !matches!(actual.observed(), Some(Ok(true))) {
                    return Ok(Pending);
                }
                ArchiveStorageDestination::Saved(actual)
            }
        };
        let settlement = NativeFilesystemArchiveSettlement {
            source: source.clone(),
            destination,
        };
        self.agent
            .completion_settlements
            .filesystem
            .get_mut(&key)
            .ok_or_else(|| MezError::invalid_state("physical archive receipt disappeared"))?
            .archive_storage = Some(settlement.clone());
        Ok(Settled(settlement))
    }

    /// Checks the stored original physical gate with fresh canonical projection.
    /// No cache or transport scalar can substitute for the original joined work.
    pub(crate) fn native_filesystem_archive_settlement_is_current(
        &mut self,
        settlement: &NativeFilesystemArchiveSettlement,
    ) -> bool {
        if !self.native_filesystem_archive_acceptance_is_current(&settlement.source) {
            return false;
        }
        let Ok(key) = self.filesystem_completion_key(settlement.source.attempt()) else {
            return false;
        };
        let Some(stored) = self
            .agent
            .completion_settlements
            .filesystem
            .get(&key)
            .and_then(|receipt| receipt.archive_storage.as_ref())
        else {
            return false;
        };
        if !stored.source.same_source(&settlement.source) {
            return false;
        }
        match (&stored.destination, &settlement.destination) {
            (
                ArchiveStorageDestination::NoPersistence,
                ArchiveStorageDestination::NoPersistence,
            ) => true,
            (ArchiveStorageDestination::Saved(left), ArchiveStorageDestination::Saved(right)) => {
                left == right && matches!(right.observed(), Some(Ok(true)))
            }
            _ => false,
        }
    }
}
