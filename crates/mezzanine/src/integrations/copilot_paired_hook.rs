//! Inert metadata shared by the managed Copilot relinker and receiving side.
//! This contract selects neither a pane nor a native writer. A receipt is
//! meaningful only after independent admission and durable settlement.

use serde::{Deserialize, Serialize};

pub(crate) const METHOD: &str = "agent/external/copilot-paired-hook";
pub(crate) const RECEIPT_PROTOCOL: &str = "copilot-paired-hook/1";
pub(crate) const GAP_PROTOCOL: &str = "copilot-paired-hook-gap/1";
/// The fixed native writer mode, shared by dispatch, spawn, and qualification.
pub(crate) const RELINKER_COMMAND: &std::ffi::CStr = c"copilot-pairing-worker";
/// An extension-owned route probe can also retry the existing classic spool head.
pub(crate) const ROUTE_COMMAND: &str = "copilot-pairing-route";
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HookEvent {
    pub(crate) event_id: String,
    pub(crate) external_session_id: String,
    pub(crate) timestamp: u64,
    pub(crate) event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) session_boundary: Option<String>,
}

impl HookEvent {
    pub(crate) fn valid(&self) -> bool {
        let session = &self.external_session_id;
        self.event_id.len() == 32
            && self
                .event_id
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            && !session.is_empty()
            && session.len() <= 128
            && session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
            && (1..=MAX_SAFE_INTEGER).contains(&self.timestamp)
            && match self.event.as_str() {
                "sessionStart" => matches!(
                    self.session_boundary.as_deref(),
                    Some("startup" | "resume" | "new")
                ),
                "userPromptSubmitted"
                | "preToolUse"
                | "postToolUse"
                | "permission_prompt"
                | "elicitation_dialog"
                | "agentStop"
                | "errorOccurred"
                | "sessionEnd" => self.session_boundary.is_none(),
                _ => false,
            }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HookReceipt<'a> {
    pub(crate) protocol: &'a str,
    pub(crate) durable: bool,
    pub(crate) event_id: &'a str,
    pub(crate) external_session_id: &'a str,
    pub(crate) pairing_generation: u64,
    pub(crate) server_instance: &'a str,
}

impl HookReceipt<'_> {
    /// Either an applied event or a recorded gap may retire the exact entry.
    /// A gap is never a positive durable acknowledgment of the event itself.
    pub(crate) fn settles(&self, event: &HookEvent, generation: u64, server: &str) -> bool {
        matches!(
            (self.protocol, self.durable),
            (RECEIPT_PROTOCOL, true) | (GAP_PROTOCOL, false)
        ) && self.event_id == event.event_id
            && self.external_session_id == event.external_session_id
            && self.pairing_generation == generation
            && self.server_instance == server
    }
}
