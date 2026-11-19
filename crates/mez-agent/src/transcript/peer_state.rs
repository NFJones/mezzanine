//! Bounded zero-model peer lifecycle controls. Decoding is descriptive only;
//! the product must qualify original System-row custody and source precedence.

use super::TranscriptContractError;
use crate::ReplayPeerState;
use serde::{Deserialize, Serialize};

pub const PEER_STATE_RECORD_MARKER: &str = "[mez-transcript-context-record/v3]\n";
const VERSION: &str = "mez-transcript-context-record/v3";

/// One original peer protection revision, without model source or ACK rights.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptPeerStateRecord {
    state: ReplayPeerState,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    version: String,
    state: ReplayPeerState,
}

impl TranscriptPeerStateRecord {
    pub fn new(state: ReplayPeerState) -> Result<Self, TranscriptContractError> {
        state.validate().map_err(|_| invalid())?;
        Ok(Self { state })
    }
    pub fn state(&self) -> &ReplayPeerState {
        &self.state
    }
    pub fn to_transcript_content(&self) -> Result<String, TranscriptContractError> {
        let wire = Wire {
            version: VERSION.into(),
            state: self.state.clone(),
        };
        let payload = serde_json::to_string(&wire).map_err(|_| invalid())?;
        if payload.len() > 4096 {
            return Err(invalid());
        }
        Ok(format!("{PEER_STATE_RECORD_MARKER}{payload}"))
    }
    pub fn from_transcript_content(content: &str) -> Result<Option<Self>, TranscriptContractError> {
        if !content.starts_with("[mez-transcript-context-record/v3]") {
            return Ok(None);
        }
        if content.len() > 8192 {
            return Err(invalid());
        }
        let payload = content
            .strip_prefix(PEER_STATE_RECORD_MARKER)
            .ok_or_else(invalid)?;
        let wire: Wire = serde_json::from_str(payload).map_err(|_| invalid())?;
        if wire.version != VERSION {
            return Err(invalid());
        }
        Self::new(wire.state).map(Some)
    }
}

fn invalid() -> TranscriptContractError {
    TranscriptContractError::new("invalid peer lifecycle control record")
}
