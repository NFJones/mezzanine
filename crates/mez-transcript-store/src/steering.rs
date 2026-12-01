//! Identity-bearing settled steering display source, separate from model history.
//!
//! Only positive local admission, explicit not-sent or restart uncertainty may
//! enter durable history. Pending source belongs to the live transient owner.
//! Exact occurrence identity permits presentation-only retry without input replay.

use mez_agent::transcript::{SteeringRecoveryReceipt, SteeringRecoveryStatus};
use serde::{Deserialize, Serialize};

use crate::error::{Result, TranscriptStoreError};

/// Version-one settled occurrence envelope, independent of configuration schema.
pub const CONTENT_TYPE: &str =
    "application/vnd.mezzanine.agent-presentation.steering-v1+json; charset=utf-8";
/// JSON escaping can expand the already bounded display source.
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// Immutable settled source and its owning conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// Explicit envelope version.
    pub version: u8,
    /// Exact durable owner; replay must not rebind this from pane metadata.
    pub conversation_id: String,
    /// Execution-inert occurrence with positively settled local evidence.
    pub receipt: SteeringRecoveryReceipt,
}

impl Source {
    /// Rejects pending or malformed evidence without changing receipt state.
    pub fn validate(&self) -> Result<()> {
        mez_agent::transcript::validate_conversation_id(&self.conversation_id)?;
        self.receipt.validate()?;
        if self.version != 1 || self.receipt.status == SteeringRecoveryStatus::Pending {
            return Err(TranscriptStoreError::invalid_args(
                "invalid settled steering source",
            ));
        }
        Ok(())
    }

    /// Encodes the exact original display source, never execution input.
    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        let encoded = serde_json::to_string(self).map_err(|_| {
            TranscriptStoreError::invalid_args("steering source encoding unavailable")
        })?;
        if encoded.len() > MAX_BYTES {
            return Err(TranscriptStoreError::invalid_args(
                "steering source budget exhausted",
            ));
        }
        Ok(encoded)
    }

    /// Decodes bounded source; corrupt envelopes cannot become ordinary speech.
    pub fn decode(encoded: &str) -> Result<Self> {
        if encoded.len() > MAX_BYTES {
            return Err(TranscriptStoreError::invalid_args(
                "steering source budget exhausted",
            ));
        }
        let source: Self = serde_json::from_str(encoded)
            .map_err(|_| TranscriptStoreError::invalid_args("invalid settled steering source"))?;
        source.validate()?;
        Ok(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact Unicode/control source survives encoding; pending and unknown
    /// versions reject rather than being promoted by the storage layer.
    #[test]
    fn settled_steering_source_preserves_identity_and_rejects_pending() {
        let mut source = Source {
            version: 1,
            conversation_id: "conversation".into(),
            receipt: SteeringRecoveryReceipt {
                occurrence: Default::default(),
                id: "occurrence".into(),
                acceptance_order: 1,
                turn_id: Some("turn".into()),
                event_sequence: Some(1),
                display: "雪\r\n\u{1b}[2J".into(),
                status: SteeringRecoveryStatus::Admitted(7),
            },
        };
        assert_eq!(Source::decode(&source.encode().unwrap()).unwrap(), source);
        source.receipt.status = SteeringRecoveryStatus::Pending;
        assert!(source.encode().is_err());
        source.receipt.status = SteeringRecoveryStatus::NotSent;
        source.version = 2;
        assert!(source.encode().is_err());
    }
}
