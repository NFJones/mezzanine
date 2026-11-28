//! Shared original-slot validation for intact mail and retired terminal history.
//! A release settles only an exact first terminal observation; it is never an ACK.

use super::*;

pub(super) struct Slots {
    pub offered: Vec<Option<u64>>,
    pub acknowledged: Vec<bool>,
    pub terminal: Vec<Option<MessageDeliveryTerminalSnapshot>>,
}

impl Slots {
    pub fn pending(&self) -> bool {
        self.acknowledged
            .iter()
            .zip(&self.terminal)
            .any(|(ack, terminal)| !*ack && terminal.is_none_or(|value| !value.released))
    }
}

/// The caller has already bounded the recipient count and charged decoder
/// scratch. No live row, endpoint or authority is installed by this validator.
pub(super) fn validate(
    record: &MessageStorageRecoveredRecord,
    count: usize,
    accepted_at_ms: u64,
    ttl_ms: Option<u64>,
    acknowledgements: impl IntoIterator<Item = (u32, u64)>,
) -> Result<Slots> {
    if record
        .expiry_observed_at_ms
        .is_some_and(|clock| ttl_ms.is_none_or(|ttl| accepted_at_ms.saturating_add(ttl) >= clock))
        || (record.expired_receipt && record.expiry_observed_at_ms.is_none())
    {
        return Err(unavailable());
    }
    let mut offered = vec![None; count];
    let mut acknowledged = vec![false; count];
    for (slot, clock) in acknowledgements {
        let slot = slot as usize;
        if slot >= count
            || acknowledged[slot]
            || ttl_ms.is_some_and(|ttl| accepted_at_ms.saturating_add(ttl) < clock)
        {
            return Err(unavailable());
        }
        acknowledged[slot] = true;
        offered[slot] = Some(clock);
    }
    let mut terminal = vec![None; count];
    for (slot, reason, observed_at_ms) in &record.terminal_observations {
        let slot = *slot as usize;
        if slot >= count
            || acknowledged[slot]
            || terminal[slot].is_some()
            || match reason {
                DeliveryTerminalReason::Expired => {
                    ttl_ms.is_none_or(|ttl| accepted_at_ms.saturating_add(ttl) >= *observed_at_ms)
                }
                DeliveryTerminalReason::RecipientRetired => *observed_at_ms < accepted_at_ms,
            }
        {
            return Err(unavailable());
        }
        terminal[slot] = Some(MessageDeliveryTerminalSnapshot {
            reason: *reason,
            observed_at_ms: *observed_at_ms,
            released: false,
            settled_by: None,
        });
    }
    if record.terminal_releases.is_empty() != record.horizon_observed_at_ms.is_none() {
        return Err(unavailable());
    }
    for index in &record.terminal_releases {
        let value = terminal
            .get_mut(*index as usize)
            .and_then(Option::as_mut)
            .ok_or_else(unavailable)?;
        if value.released
            || record.horizon_observed_at_ms.is_none_or(|clock| {
                clock.saturating_sub(value.observed_at_ms) < MESSAGE_TERMINAL_HANDOFF_MS
            })
        {
            return Err(unavailable());
        }
        value.released = true;
        value.settled_by = Some(MessageTerminalSettledBy::HorizonRelease);
    }
    for index in &record.terminal_consumptions {
        let value = terminal
            .get_mut(*index as usize)
            .and_then(Option::as_mut)
            .ok_or_else(unavailable)?;
        if value.released {
            return Err(unavailable());
        }
        value.released = true;
        value.settled_by = Some(MessageTerminalSettledBy::SenderConsumption);
    }
    Ok(Slots {
        offered,
        acknowledged,
        terminal,
    })
}
