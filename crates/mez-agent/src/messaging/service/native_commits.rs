//! Exact offered native commits at authoritative recipient retirement.
//!
//! The trusted native context owner supplies only occurrences it has already
//! canonically committed. This operation validates every frozen own offer
//! before changing any ACK, then ends the registration interval atomically.
//! It does not infer commit from a cumulative cursor, expire mail, disclose
//! payloads or release another recipient's shared obligation. The ended floor
//! makes individually committed rows coherent without a live cursor frontier.

use super::*;

impl MessageService {
    /// Ends an exact current registration after acknowledging only the supplied
    /// genuinely offered canonical native commits. The adapter owns proof of
    /// application commit; this API has no wire action. All claims validate
    /// before mutation. Foreign, missing, duplicate, unoffered or terminal
    /// claims fail; poisoned evidence returns InvalidState. Other recipient
    /// obligations remain pending for explicit terminal maintenance or ACK.
    pub fn retire_agent_identity_with_committed_occurrences(
        &mut self,
        recipient: &AgentId,
        committed: &[MessageSequence],
    ) -> Result<bool> {
        let completed = self.commit_native_retirement_occurrences(recipient, committed)?;
        let retired = self.retire_agent_identity(recipient);
        if !committed.is_empty() {
            self.release_completed_pending_sequences(completed);
        }
        Ok(retired)
    }

    /// Ends a resident registration and installs a fresh subscription in the
    /// same operation. All fallible checks precede acknowledgement and rollover.
    /// The fresh cursor is a scan starting point, not an ACK for the old owner.
    pub fn roll_resident_identity_with_committed_occurrences(
        &mut self,
        recipient: &AgentId,
        committed: &[MessageSequence],
        now_ms: u64,
        preserve_objective: bool,
    ) -> Result<()> {
        if self.storage_custody.is_some() {
            return Err(MessageError::invalid_state(
                "resident rollover requires memory custody",
            ));
        }
        let mut identity = self.registered.get(recipient).cloned().ok_or_else(|| {
            MessageError::invalid_state("resident rollover requires a current registration")
        })?;
        if !preserve_objective {
            identity.objective = None;
        }
        self.retire_agent_identity_with_committed_occurrences(recipient, committed)?;
        self.insert_registered_identity(identity, now_ms);
        self.install_retained_start_subscription(recipient);
        Ok(())
    }

    /// Validates and commits exact offered slots; returns only rows made
    /// releasable by this batch. Unrelated pending rows are not mutated.
    fn commit_native_retirement_occurrences(
        &self,
        recipient: &AgentId,
        committed: &[MessageSequence],
    ) -> Result<Vec<MessageSequence>> {
        if committed.len() > self.custody_limits().per_recipient {
            return Err(MessageError::invalid_args(
                "native retirement commit batch exceeds recipient bound",
            ));
        }
        let mut seen = HashSet::new();
        let mut guards = Vec::new();
        let mut completed = Vec::new();
        for sequence in committed {
            if !seen.insert(*sequence) {
                return Err(MessageError::invalid_args(
                    "native retirement commit is duplicated",
                ));
            }
            let row = self.pending.get(sequence).ok_or_else(|| {
                MessageError::invalid_args("native retirement occurrence is unavailable")
            })?;
            if !self.accepted_recipient(row, recipient) {
                return Err(MessageError::forbidden(
                    "native retirement recipient interval changed",
                ));
            }
            let index = row
                .recipient_bindings
                .iter()
                .position(|(id, _)| id == recipient)
                .ok_or_else(|| {
                    MessageError::forbidden("native retirement recipient is not accepted")
                })?;
            if super::offers::offered_at(row, recipient)?.is_none() {
                return Err(MessageError::invalid_args(
                    "native retirement commit was not offered",
                ));
            }
            let acknowledged = row.acknowledged.lock().map_err(|_| unavailable())?;
            let terminal = row.terminal.lock().map_err(|_| unavailable())?;
            if acknowledged.len() != row.recipient_bindings.len()
                || terminal.len() != acknowledged.len()
            {
                return Err(unavailable());
            }
            if terminal[index].is_some() {
                return Err(MessageError::invalid_args(
                    "terminal mail cannot become a native commit",
                ));
            }
            if acknowledged.iter().zip(terminal.iter()).enumerate().all(
                |(slot, (ack, terminal))| {
                    slot == index || *ack || terminal.is_some_and(|terminal| terminal.released)
                },
            ) {
                completed.push(*sequence);
            }
            guards.push((acknowledged, index));
        }
        for (mut acknowledged, index) in guards {
            acknowledged[index] = true;
        }
        Ok(completed)
    }
}

/// A poisoned reservation cannot authorize either positive commit or loss.
fn unavailable() -> MessageError {
    MessageError::invalid_state("native retirement commit evidence is unavailable")
}
