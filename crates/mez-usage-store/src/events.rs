//! Immutable native expense and bounded raw-event retention in the usage ledger.

use mez_agent::{ModelTokenUsage, ModelTokenUsageKey};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::{AccountingProjectId, UsageStoreError, row_optional_u64, row_u64, sqlite_i64};

/// Raw-event retention, including one day of boundary safety margin.
pub const TOKEN_USAGE_RETENTION_DAYS: u64 = 91;

/// One immutable provider/model usage delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenUsageEvent {
    /// Stable idempotency key for this accounting delta.
    pub id: String,
    /// Immutable project attribution; legacy/unqualified expense stays absent.
    pub project: Option<AccountingProjectId>,
    /// UTC Unix timestamp at which the provider result settled.
    pub observed_at_unix_seconds: u64,
    /// Provider/model identity reported by the selected profile.
    pub model: ModelTokenUsageKey,
    /// Provider-reported token counters for this delta.
    pub usage: ModelTokenUsage,
}

impl TokenUsageEvent {
    /// Rejects an empty identity before opening or writing the ledger.
    pub fn validate_id(&self) -> Result<(), UsageStoreError> {
        if self.id.trim().is_empty() {
            return Err(UsageStoreError::InvalidArgs(
                "token usage event id must not be empty".into(),
            ));
        }
        Ok(())
    }
}

/// Prunes raw history but leaves stream high-water marks as replay tombstones.
pub fn prune_expired_usage(connection: &Connection, now: u64) -> Result<(), UsageStoreError> {
    let oldest_retained = now.saturating_sub(TOKEN_USAGE_RETENTION_DAYS.saturating_mul(86_400));
    connection.execute(
        "DELETE FROM token_usage_events WHERE observed_at < ?1",
        [sqlite_i64(oldest_retained, "retention cutoff")?],
    )?;
    connection.execute(
        "DELETE FROM external_usage_receipts WHERE observed_at < ?1",
        [sqlite_i64(oldest_retained, "retention cutoff")?],
    )?;
    Ok(())
}

/// Appends one non-zero event; identical replay is inert and changed replay
/// conflicts. This operation never commits the caller's transaction.
pub fn append_native_event_in_transaction(
    transaction: &Transaction<'_>,
    event: &TokenUsageEvent,
) -> Result<bool, UsageStoreError> {
    event.validate_id()?;
    let existing = transaction.query_row(
        "SELECT observed_at, provider, model, input_tokens, output_tokens, reasoning_tokens,
                cached_input_tokens, cache_write_input_tokens, project_id FROM token_usage_events WHERE id = ?1 AND event_source = 'native'",
        [&event.id], |row| Ok(TokenUsageEvent {
            id: event.id.clone(), project: row.get::<_, Option<String>>(8)?.map(AccountingProjectId::from_stored)
                .transpose().map_err(|error| rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(error)))?,
            observed_at_unix_seconds: row_u64(row, 0)?,
            model: ModelTokenUsageKey::new(row.get::<_, String>(1)?, row.get::<_, String>(2)?),
            usage: ModelTokenUsage { input_tokens: row_u64(row, 3)?, output_tokens: row_u64(row, 4)?,
                reasoning_tokens: row_u64(row, 5)?, cached_input_tokens: row_optional_u64(row, 6)?,
                cache_write_input_tokens: row_optional_u64(row, 7)? },
        }),
    ).optional()?;
    if let Some(existing) = existing {
        if existing != *event {
            return Err(UsageStoreError::Conflict(
                "token usage event id has conflicting payload".into(),
            ));
        }
        return Ok(false);
    }
    if event.usage.is_zero() {
        return Ok(false);
    }
    let changed = transaction.execute(
        "INSERT INTO token_usage_events (
             id, observed_at, provider, model, input_tokens, output_tokens,
             reasoning_tokens, cached_input_tokens, cache_write_input_tokens, project_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            event.id,
            sqlite_i64(event.observed_at_unix_seconds, "timestamp")?,
            event.model.provider,
            event.model.model,
            sqlite_i64(event.usage.input_tokens, "input tokens")?,
            sqlite_i64(event.usage.output_tokens, "output tokens")?,
            sqlite_i64(event.usage.reasoning_tokens, "reasoning tokens")?,
            event
                .usage
                .cached_input_tokens
                .map(|value| sqlite_i64(value, "cached input tokens"))
                .transpose()?,
            event
                .usage
                .cache_write_input_tokens
                .map(|value| sqlite_i64(value, "cache-write input tokens"))
                .transpose()?,
            event.project.as_ref().map(AccountingProjectId::as_str),
        ],
    )?;
    Ok(changed == 1)
}
