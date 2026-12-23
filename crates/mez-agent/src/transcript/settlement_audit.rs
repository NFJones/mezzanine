//! Completion bookkeeping persisted beside, but not in, canonical chronology.

use serde::{Deserialize, Serialize};

use super::{
    TranscriptContextEvent, TranscriptContextRecord, TranscriptContractError, TranscriptEntry,
    TranscriptRole,
};
use crate::{ContextBlock, ContextBlockRecord, ContextExecutionGroupId, ContextSourceKind};

const MARKER: &str = "[mez-transcript-context-record/v4]\n";
const PREFIX: &str = "[mez-transcript-context-record/v4]";
const LABEL: &str = "completion settlement evidence v1";
const LIMIT: usize = 4 * 1024 * 1024;

/// An immutable audit record. Its identity supports durable retry deduplication;
/// it supplies no canonical event, execution membership, or lifecycle proof.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptSettlementAudit {
    group: String,
    record: ContextBlockRecord,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    completion_settlement: Settlement,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settlement {
    version: u32,
    group: String,
    turn_id: String,
    #[serde(rename = "admitted_actions")]
    _admitted: Vec<(String, String, usize)>,
    #[serde(rename = "issued_attempts")]
    _issued: Vec<(String, String)>,
    #[serde(rename = "retained_delivery_ids")]
    _retained: Vec<(String, String)>,
    #[serde(rename = "context_committed_ids")]
    _committed: Vec<(String, String)>,
    #[serde(rename = "required_failures")]
    _failures: Vec<Failure>,
    #[serde(rename = "possible_effects")]
    _possible_effects: bool,
    automatic_replay_allowed: bool,
    candidate_witness_is_gate_or_disk_acceptance: bool,
    #[serde(rename = "paint_revoked")]
    _paint_revoked: bool,
    #[serde(rename = "original_loop_role")]
    _original_loop_role: Option<serde_json::Value>,
    #[serde(rename = "task_result_milestone")]
    _task_result: String,
    #[serde(rename = "scheduler_milestone")]
    _scheduler: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    #[serde(rename = "stage")]
    _stage: String,
    #[serde(rename = "error_kind")]
    _kind: String,
    #[serde(rename = "action_id")]
    _action_id: Option<String>,
    #[serde(rename = "attempt")]
    _attempt: Option<String>,
}

impl TranscriptSettlementAudit {
    /// Encodes an archive-only observation using the original candidate identity.
    pub fn encode(
        group: ContextExecutionGroupId,
        record: ContextBlockRecord,
        content: String,
    ) -> Result<String, TranscriptContractError> {
        let value = Self {
            group: group.as_str().into(),
            record,
            content,
        };
        value.validate(None)?;
        let payload = serde_json::to_string(&value).map_err(|_| invalid())?;
        if payload.len().saturating_add(MARKER.len()) > LIMIT {
            return Err(invalid());
        }
        Ok(format!("{MARKER}{payload}"))
    }

    /// Decodes only this format; recognized invalid records fail closed.
    pub fn decode(content: &str) -> Result<Option<Self>, TranscriptContractError> {
        if !content.starts_with(PREFIX) {
            return Ok(None);
        }
        if content.len() > LIMIT {
            return Err(invalid());
        }
        let value: Self = serde_json::from_str(content.strip_prefix(MARKER).ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        value.validate(None)?;
        Ok(Some(value))
    }

    /// Checks the audit payload against the original physical row's producer.
    pub fn validate_row(&self, row: &TranscriptEntry) -> Result<(), TranscriptContractError> {
        if row.role != TranscriptRole::System {
            return Err(invalid());
        }
        self.validate(Some(&row.turn_id))
    }

    /// Returns the physical evidence identity, not a model occurrence claim.
    pub fn record(&self) -> ContextBlockRecord {
        self.record
    }

    /// Borrows the original evidence payload for archive inspection only.
    pub fn evidence(&self) -> &str {
        &self.content
    }

    /// Identifies immutable audit evidence in an original System row.
    pub fn is_audit_row(row: &TranscriptEntry) -> Result<bool, TranscriptContractError> {
        if row.role != TranscriptRole::System {
            return Ok(false);
        }
        if let Some(audit) = Self::decode(&row.content)? {
            audit.validate_row(row)?;
            return Ok(true);
        }
        Ok(
            TranscriptContextRecord::from_transcript_content(&row.content)?
                .is_some_and(|record| Self::is_legacy_row(row, &record)),
        )
    }

    /// Recognizes only the legacy archive-only producer image. Callers must
    /// independently reject any contradictory checkpoint or control claim.
    pub fn is_legacy_row(row: &TranscriptEntry, record: &TranscriptContextRecord) -> bool {
        let TranscriptContextEvent::ExecutionBlock {
            source: ContextSourceKind::CommittedEvidence,
            label,
            content,
            execution_group_id: Some(group),
            ordinal: Some(ordinal),
            provider_owner: None,
            ..
        } = record.event()
        else {
            return false;
        };
        row.role == TranscriptRole::System
            && label == LABEL
            && *ordinal != 0
            && record.stable_records().is_none()
            && evidence_matches(group.as_str(), content, Some(&row.turn_id))
            && record.record().restored(&evidence_block(content)).is_ok()
    }

    fn validate(&self, turn: Option<&str>) -> Result<(), TranscriptContractError> {
        ContextExecutionGroupId::new(&self.group).map_err(|_| invalid())?;
        if !evidence_matches(&self.group, &self.content, turn) {
            return Err(invalid());
        }
        self.record
            .restored(&evidence_block(&self.content))
            .map_err(|_| invalid())?;
        Ok(())
    }
}

fn evidence_matches(group: &str, content: &str, turn: Option<&str>) -> bool {
    if content.len() > LIMIT {
        return false;
    }
    let Ok(Evidence {
        completion_settlement: evidence,
    }) = serde_json::from_str(content)
    else {
        return false;
    };
    let Some((owner, digest)) = group.rsplit_once(":provider-response:") else {
        return false;
    };
    evidence.version == 1
        && !evidence.automatic_replay_allowed
        && !evidence.candidate_witness_is_gate_or_disk_acceptance
        && evidence.group == group
        && evidence.turn_id == owner
        && turn.is_none_or(|turn| turn == owner)
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn evidence_block(content: &str) -> ContextBlock {
    ContextBlock::evidence_event(ContextSourceKind::CommittedEvidence, LABEL, content)
}

fn invalid() -> TranscriptContractError {
    TranscriptContractError::new("invalid completion settlement audit record")
}
