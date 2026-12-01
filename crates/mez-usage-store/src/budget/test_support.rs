//! Access to exact storage mechanics for connected product fixtures only.

use rusqlite::{Connection, Transaction};

use super::{Result, receipts};

/// Seeds an old registration within the fixture's transaction.
pub fn register_attempt(tx: &Transaction<'_>, attempt: &receipts::BudgetAttempt) -> Result<bool> {
    receipts::register_attempt(tx, attempt)
}

/// Observes the same union used by the admission writer.
pub fn outstanding_attempts(connection: &Connection) -> Result<i64> {
    receipts::outstanding_attempts(connection)
}
