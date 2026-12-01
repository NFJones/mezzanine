//! Canonical transcript-row TSV encoding and decoding.
//!
//! The format is append-only and line-oriented so saved conversations remain
//! inspectable without a database. Fields are escaped for tabs, newlines,
//! carriage returns, and backslashes. NUL-bearing content uses the versioned
//! `mez-agent-transcript/2` escape; older rows keep the v1 grammar.

use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

use crate::error::{Result, TranscriptStoreError as MezError};

/// Original transcript row grammar.
const TRANSCRIPT_VERSION: &str = "mez-agent-transcript/1";
/// Transcript rows with a reversible NUL escape in their content field.
const TRANSCRIPT_NUL_VERSION: &str = "mez-agent-transcript/2";

/// Encodes one canonical transcript entry into the durable TSV format.
pub fn encode_transcript_entry(entry: &TranscriptEntry) -> Result<String> {
    entry.validate()?;
    let has_nul = entry.content.contains('\0');
    let mut fields = [
        if has_nul {
            TRANSCRIPT_NUL_VERSION
        } else {
            TRANSCRIPT_VERSION
        }
        .to_string(),
        entry.conversation_id.clone(),
        entry.sequence.to_string(),
        entry.created_at_unix_seconds.to_string(),
        role_name(entry.role).to_string(),
        entry.turn_id.clone(),
        entry.agent_id.clone(),
        entry.pane_id.clone(),
        entry.content.clone(),
    ]
    .into_iter()
    .map(|field| escape_field(&field))
    .collect::<Vec<String>>();
    if has_nul {
        fields[8] = fields[8].replace('\0', "\\0");
    }
    Ok(fields.join("\t"))
}

/// Decodes one canonical transcript entry from the durable TSV format.
pub fn decode_transcript_entry(line: &str) -> Result<TranscriptEntry> {
    let nul_version = line.starts_with(&format!("{TRANSCRIPT_NUL_VERSION}\t"));
    if line.contains('\0') {
        return Err(MezError::invalid_args(
            "transcript row contains an unescaped NUL",
        ));
    }
    let fields = split_fields_with_nul_escape(line, nul_version)?;
    if fields.len() != 9
        || !(fields[0] == TRANSCRIPT_VERSION
            || (nul_version && fields[0] == TRANSCRIPT_NUL_VERSION))
    {
        return Err(MezError::invalid_args("invalid transcript entry"));
    }
    let entry = TranscriptEntry {
        conversation_id: fields[1].clone(),
        sequence: parse_u64(&fields[2], "sequence")?,
        created_at_unix_seconds: parse_u64(&fields[3], "created_at_unix_seconds")?,
        role: parse_role(&fields[4])?,
        turn_id: fields[5].clone(),
        agent_id: fields[6].clone(),
        pane_id: fields[7].clone(),
        content: fields[8].clone(),
    };
    entry.validate()?;
    Ok(entry)
}

/// Returns the stored role token for one transcript role.
fn role_name(role: TranscriptRole) -> &'static str {
    match role {
        TranscriptRole::User => "user",
        TranscriptRole::Assistant => "assistant",
        TranscriptRole::Tool => "tool",
        TranscriptRole::System => "system",
    }
}

/// Parses one stored transcript role token.
fn parse_role(value: &str) -> Result<TranscriptRole> {
    match value {
        "user" => Ok(TranscriptRole::User),
        "assistant" => Ok(TranscriptRole::Assistant),
        "tool" => Ok(TranscriptRole::Tool),
        "system" => Ok(TranscriptRole::System),
        _ => Err(MezError::invalid_args("unknown transcript role")),
    }
}

/// Parses one unsigned transcript field.
fn parse_u64(value: &str, label: &str) -> Result<u64> {
    value
        .parse::<u64>()
        .map_err(|_| MezError::invalid_args(format!("invalid transcript {label}")))
}

/// Escapes one field for the line-oriented transcript format.
fn escape_field(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// Decodes the transcript-only NUL escape without changing other TSV formats.
fn split_fields_with_nul_escape(line: &str, allow_nul: bool) -> Result<Vec<String>> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\t' => {
                fields.push(field);
                field = String::new();
            }
            '\\' => {
                let escaped = chars
                    .next()
                    .ok_or_else(|| MezError::invalid_args("trailing transcript escape"))?;
                field.push(match escaped {
                    '\\' => '\\',
                    't' => '\t',
                    'n' => '\n',
                    'r' => '\r',
                    '0' if allow_nul => '\0',
                    _ => return Err(MezError::invalid_args("unsupported transcript escape")),
                });
            }
            _ => field.push(ch),
        }
    }
    fields.push(field);
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::{decode_transcript_entry, encode_transcript_entry};
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    /// Builds one minimal valid transcript row for codec tests.
    fn entry(role: TranscriptRole) -> TranscriptEntry {
        TranscriptEntry {
            conversation_id: "conv1".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1_700_000_000,
            role,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-1".to_string(),
            pane_id: "%1".to_string(),
            content: "hello".to_string(),
        }
    }

    /// Verifies TSV escaping preserves newlines and tabs across a round trip.
    #[test]
    fn transcript_entry_round_trips_escaped_content() {
        let original = TranscriptEntry {
            content: "line one\nline\ttwo".to_string(),
            ..entry(TranscriptRole::Tool)
        };

        let decoded =
            decode_transcript_entry(&encode_transcript_entry(&original).unwrap()).unwrap();

        assert_eq!(decoded, original);
    }

    /// NUL-bearing output uses a versioned escape on disk and recovers its exact
    /// content while older transcript rows retain their existing grammar.
    #[test]
    fn transcript_entry_round_trips_control_bearing_content() {
        let original = TranscriptEntry {
            content: "before\0after\\0\nline".to_string(),
            ..entry(TranscriptRole::Tool)
        };
        let encoded = encode_transcript_entry(&original).unwrap();
        assert!(encoded.starts_with("mez-agent-transcript/2\t"));
        assert!(!encoded.contains('\0'));
        assert_eq!(decode_transcript_entry(&encoded).unwrap(), original);
        assert!(
            decode_transcript_entry(
                &encoded.replace("mez-agent-transcript/2", "mez-agent-transcript/1")
            )
            .is_err()
        );
    }
}
