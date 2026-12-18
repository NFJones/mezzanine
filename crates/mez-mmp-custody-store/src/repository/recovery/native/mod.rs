//! Private current-context qualification inside the original cold read snapshot.
//!
//! Guarded publication facts, their allocation/generation and actual private
//! session evidence must agree. Unknown legacy/unpublished endpoints remain
//! unavailable; corrupt storage or a changed private source poisons the whole
//! candidate. This port never restores a raw registration or reconnect bearer.

use super::*;
use mez_agent::messaging::{
    MessageNativeContinuitySnapshot, MessageNativeRecovery, MessageNativeRecoveryRecord,
    MessageNativeRecoveryStore, MessageRecoveredNativeBinding, MessageService, MessageStorageScope,
};
use mez_transcript_store::NativeMetadataOrigin;

/// Original transcript proof plus a product check that can only veto a binding.
/// The product retains live runtime validation and installation authority.
pub struct NativeRecoveryContext<'a> {
    pub origin: &'a NativeMetadataOrigin,
    pub eligible: &'a dyn Fn(&MessageNativeContinuitySnapshot) -> bool,
}

/// Combines the held original read snapshot with actual private current context.
pub(super) fn recover(
    store: &MmpCustodyStore,
    transaction: &rusqlite::Transaction<'_>,
    context: &NativeRecoveryContext<'_>,
    service: MessageService,
    scope: &MessageStorageScope,
) -> Result<(MessageService, Vec<MessageRecoveredNativeBinding>)> {
    let origin = context.origin;
    if origin.session_id() != store.owner {
        return Err(invalid("foreign native metadata session"));
    }
    origin.revalidate()?;
    let mut port = Port {
        store,
        transaction,
        context,
    };
    let recovered = service
        .recover_native_context(scope, &mut port)
        .map_err(|e| invalid(&format!("native construction refused: {e}")))?;
    origin.revalidate()?;
    Ok(recovered)
}

struct Port<'a, 'conn> {
    store: &'a MmpCustodyStore,
    transaction: &'a rusqlite::Transaction<'conn>,
    context: &'a NativeRecoveryContext<'a>,
}
impl MessageNativeRecoveryStore for Port<'_, '_> {
    fn recover(&mut self, target: &mut MessageNativeRecovery) -> mez_agent::messaging::Result<()> {
        let result = (|| -> Result<()> {
            if !std::ptr::eq(&self.store.connection, &**self.transaction) {
                return Err(invalid("foreign native read snapshot"));
            }
            let state = self.store.checked_state(self.transaction)?;
            if !state.watermark_origin_trusted {
                return Err(invalid("native allocator origin is unknown"));
            }
            for (pane, conversation, incarnation) in self.context.origin.native_bindings() {
                let agent = format!("agent-{pane}");
                let key = crate::repository::native_continuity::record_key(&agent);
                let Some(record) = self
                    .store
                    .read_native_continuity_in_snapshot(self.transaction, &key)?
                else {
                    continue;
                };
                let Some(generation) = record.publication_generation() else {
                    continue;
                };
                if generation > state.generation as u64 {
                    return Err(invalid("native publication is in the future"));
                }
                if self.store.native_registration_has_ended(
                    self.transaction,
                    &record.snapshot.native,
                    record.snapshot.registered_after_sequence,
                    Some(generation),
                )? {
                    continue;
                }
                let fact = &record.snapshot;
                if fact.native.agent_id != agent
                    || fact.native.shell_incarnation != incarnation
                    || fact.native.owner.conversation_id() != conversation
                    || fact.identity.pane_id.as_deref() != Some(pane)
                {
                    continue;
                }
                // This is a live publication for the current private epoch, not
                // an old observation. Installing a partial topology would replace
                // its active metadata and strand any original delivery slots.
                if !(self.context.eligible)(fact) {
                    return Err(invalid(
                        "current native binding absent from restored context",
                    ));
                }
                target
                    .restore_binding(MessageNativeRecoveryRecord {
                        snapshot: record.snapshot,
                        admission_available: true,
                        delivery_available: true,
                        observed_at_ms: 0,
                    })
                    .map_err(lower_error)?;
            }
            Ok(())
        })();
        result.map_err(lower_error)
    }
}

/// Preserves source context while crossing the lower trusted-port error boundary.
fn lower_error(error: impl std::fmt::Display) -> mez_agent::messaging::MessageError {
    mez_agent::messaging::MessageError::invalid_state(format!(
        "MMP native original/context qualification: {error}"
    ))
}
