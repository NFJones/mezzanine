//! Atomic native authorization, separate from bookkeeping registration.
//!
//! A committed authorization is issued exposure even if its reply is lost or
//! its one-use permit is dropped. Recovery returns only immutable evidence,
//! never another permit. Terminal expense is not local worker retirement:
//! the separate retirement/receipt transaction requires original consumed grant
//! custody and scoped transport evidence, or actual withdrawal of a retained
//! never-consumed permit after its original writer joins. Retirement never
//! deletes this grant or supplies another permit; production assembly remains staged.

use super::*;
use membership::BudgetMembership;
use mez_agent::token_budget::{BudgetAttemptId, BudgetLimits};
use mez_transcript_store::BudgetBindingLease;
use receipts::BudgetAttempt;
use rusqlite::{OptionalExtension, params};

/// Shared bound for native authorization and descriptive wait pacing. A free
/// slot is not a reservation; the granting transaction must recheck it.
pub const MAX_OUTSTANDING_BUDGET_ATTEMPTS: i64 = 4096;

/// Exact independent revisions observed in the granting writer transaction.
/// Global projection and root override revisions cannot be summed or aliased.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetAdmissionRevisions {
    pub projection: u64,
    pub root_policy: u64,
    pub accounting: u64,
}

/// One read-only snapshot for pacing an already-held original request. This is
/// descriptive, never a grant: the actual authorization transaction must still
/// recheck membership, current policy, counters and exposure before a send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetAdmissionWaitState {
    pub revisions: BudgetAdmissionRevisions,
    pub limits: Option<BudgetLimits>,
    pub known: UsageTotals,
    pub coverage: UsageCoverage,
    pub root_outstanding: bool,
    /// Outstanding admissions/attempts for this root only.
    pub root_unsettled_attempts: i64,
    /// Store-global outstanding attempts for capacity pacing.
    pub outstanding_attempts: i64,
}

/// Durable grant evidence. Cloning/deserializing it grants no send authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetAdmissionOutcome {
    pub namespace: String,
    pub attempt: BudgetAttemptId,
    pub root: BudgetRootId,
    pub conversation: String,
    pub owner: String,
    pub revisions: BudgetAdmissionRevisions,
    pub limits: BudgetLimits,
    pub known: UsageTotals,
}

/// Local, nonnumeric refusals do not acquire retry authority from error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetAdmissionHold {
    PolicyUnavailable,
    Exhausted {
        input: bool,
        output: bool,
    },
    /// Includes unlimited exposure issued before finite policy was installed.
    OutstandingExposure,
    Capacity,
    /// A failed BEGIN wrote nothing and an exact read found no authorization.
    /// This is operational contention, not numeric budget exhaustion.
    StorageContention,
    /// Registration alone cannot be upgraded into another possible send.
    RegistrationOnly,
}

/// Only the successful *new* transaction returns a permit. An exact replay is
/// evidence of possible issue, not permission to repeat the physical request.
#[derive(Debug)]
pub enum BudgetAttemptAdmission {
    Authorized(BudgetSendPermit),
    PreviouslyAuthorized(BudgetAdmissionOutcome),
    Held(BudgetAdmissionHold),
}

/// Not Clone or serializable; holds original native lifetime custody. There is
/// intentionally no constructor from a retained database outcome.
#[derive(Debug)]
pub struct BudgetSendPermit {
    outcome: BudgetAdmissionOutcome,
    lease: BudgetBindingLease,
}

/// Consumed grant custody retained by the actual request owner until its worker
/// retires. This is not a second send permit or a retirement witness.
#[derive(Debug)]
pub struct BudgetIssuedAttempt {
    outcome: BudgetAdmissionOutcome,
    _lease: BudgetBindingLease,
}

impl BudgetIssuedAttempt {
    /// Descriptive evidence only; cloning it cannot recreate a permit.
    pub fn outcome(&self) -> &BudgetAdmissionOutcome {
        &self.outcome
    }
}

impl BudgetSendPermit {
    /// Revalidate native custody before the caller's final local admission
    /// point. Refusal returns THIS unconsumed grant for exact withdrawal; a
    /// successful check is followed only by moves, never another I/O or await.
    pub fn consume_if_live(
        self,
        live: impl FnOnce() -> bool,
    ) -> Result<std::result::Result<BudgetIssuedAttempt, Self>> {
        self.lease.revalidate()?;
        if !live() {
            return Ok(Err(self));
        }
        Ok(Ok(BudgetIssuedAttempt {
            outcome: self.outcome,
            _lease: self.lease,
        }))
    }

    /// Evidence from this original grant; it cannot construct another permit.
    pub fn outcome(&self) -> &BudgetAdmissionOutcome {
        &self.outcome
    }

    /// Worker-only consumption immediately before the concrete send. Failure
    /// retains durable exposure; it must not erase a possibly issued attempt.
    /// This grants only budget permission, never pause/Stop/approval bypass.
    pub fn consume(self) -> Result<BudgetIssuedAttempt> {
        self.lease.revalidate()?;
        Ok(BudgetIssuedAttempt {
            outcome: self.outcome,
            _lease: self.lease,
        })
    }
}

/// Reads only from the caller's transaction: a second connection would not
/// inherit its writer ordering or its pinned accounting-store identity.
fn activity_state(
    tx: &rusqlite::Connection,
    member: &BudgetMembership,
    owner: &str,
    lease: &BudgetBindingLease,
) -> Result<BudgetAdmissionWaitState> {
    if namespace(tx)? != member.namespace {
        return Err(MezError::conflict("budget wait namespace mismatch"));
    }
    let original = membership::membership(tx, &member.conversation)?;
    let binding: Option<String> = tx
        .query_row(
            "SELECT owner FROM budget_bindings WHERE conversation=?1",
            [&member.conversation],
            |r| r.get(0),
        )
        .optional()?;
    if original != Some((member.clone(), BudgetMembershipState::Active))
        || binding.as_deref() != Some(owner)
    {
        return Err(MezError::conflict(
            "budget wait original binding unavailable",
        ));
    }
    let projection = policy_projection::read_projection(tx)?;
    let account = account(tx, &member.root)?;
    let limits = projection.admission_policy().map(|defaults| BudgetLimits {
        input: account.input_override.resolve(defaults.input),
        output: account.output_override.resolve(defaults.output),
    });
    let root_outstanding = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM budget_admissions WHERE root=?1 AND retired_receipt IS NULL)
         OR EXISTS(SELECT 1 FROM budget_attempts WHERE root=?1 AND terminal=0)",
        [member.root.as_str()],
        |r| r.get(0),
    )?;
    let unsettled: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM budget_attempts WHERE root=?1 AND terminal=0)",
        [member.root.as_str()],
        |r| r.get(0),
    )?;
    let coverage = if unsettled {
        UsageCoverage::default()
    } else {
        account.coverage
    };
    let root_unsettled_attempts = tx.query_row(
        "SELECT COUNT(*) FROM (
             SELECT id FROM budget_attempts WHERE root=?1 AND terminal=0
             UNION SELECT attempt FROM budget_admissions WHERE root=?1 AND retired_receipt IS NULL
         )",
        [member.root.as_str()],
        |r| r.get(0),
    )?;
    let state = BudgetAdmissionWaitState {
        revisions: BudgetAdmissionRevisions {
            projection: projection.revision,
            root_policy: account.policy_revision,
            accounting: account.accounting_revision,
        },
        limits,
        known: account.known,
        coverage,
        root_outstanding,
        root_unsettled_attempts,
        outstanding_attempts: receipts::outstanding_attempts(tx)?,
    };
    lease.revalidate()?;
    Ok(state)
}

pub(super) fn initialize_schema(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    // No migration invents authorization for older registered attempts.
    tx.execute_batch(
        "CREATE TABLE budget_admissions (
            attempt TEXT PRIMARY KEY NOT NULL REFERENCES budget_attempts(id),
            root TEXT NOT NULL REFERENCES budget_roots(id),
            body TEXT NOT NULL CHECK(length(CAST(body AS BLOB))<=4096));
         CREATE INDEX budget_admissions_root ON budget_admissions(root);",
    )?;
    Ok(())
}

impl BudgetStore {
    /// Observe dependencies through one existing-store read transaction. The
    /// native binding is checked, but no attempt, receipt, lease or policy is
    /// installed/refreshed. An absent/replaced store is unavailable, never zero.
    pub fn budget_admission_wait_state(
        &self,
        member: &BudgetMembership,
        owner: &str,
        lease: &BudgetBindingLease,
    ) -> Result<BudgetAdmissionWaitState> {
        validate_id(owner)?;
        if !lease.matches(member, owner) {
            return Err(MezError::conflict("budget wait native subject mismatch"));
        }
        lease.revalidate()?;
        let mut connection = self.open_budget_query()?;
        let tx = connection.transaction()?;
        activity_state(&tx, member, owner, lease)
    }

    /// Off-actor only. Orders one exact offer's in-memory claim transition with
    /// existing policy/accounting writers. The callback MUST perform only its
    /// sealed atomic transition: no I/O, actor request, wait or execution. No
    /// inference attempt, receipt, policy change or second ledger is created.
    /// A returned snapshot alone grants nothing; only that transition claims.
    pub fn claim_budget_activity(
        &self,
        member: &BudgetMembership,
        owner: &str,
        lease: &BudgetBindingLease,
        claim: impl FnOnce(),
    ) -> Result<BudgetAdmissionWaitState> {
        validate_id(owner)?;
        if !lease.matches(member, owner) {
            return Err(MezError::conflict("budget claim native subject mismatch"));
        }
        lease.revalidate()?;
        let mut connection = self.open_budget()?;
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let state = activity_state(&tx, member, owner, lease)?;
        if state.limits.is_some_and(|limits| {
            !limits.input.exhausted(state.known.input)
                && !limits.output.exhausted(state.known.output)
        }) {
            claim();
        }
        // This transaction writes no database rows. Release its ordering lock
        // before returning to any actor or physical effect. Failure withholds
        // the outcome; the caller's original guard revokes an unconsumed claim.
        tx.rollback()?;
        Ok(state)
    }

    /// Existing-store read-only reconciliation. A lost grant reply is never
    /// repaired by granting again, even after a later policy edit or restart.
    pub fn budget_attempt_admission(
        &self,
        attempt: &BudgetAttempt,
    ) -> Result<Option<BudgetAdmissionOutcome>> {
        attempt.validate()?;
        let mut connection = self.open_budget_query()?;
        let tx = connection.transaction()?;
        if namespace(&tx)? != attempt.namespace {
            return Err(MezError::conflict("budget admission namespace mismatch"));
        }
        read_admission(&tx, attempt)
    }

    /// Linearizes current policy, usage, original native membership/binding and
    /// exposure with receipt/policy writers. Called off actor, just before one
    /// physical attempt, never as a queued/preparation-time reusable decision.
    /// Held admission writes nothing and consumes no accounting/attempt ID.
    pub fn authorize_budget_attempt(
        &self,
        attempt: &BudgetAttempt,
        member: &BudgetMembership,
        owner: &str,
        lease: &BudgetBindingLease,
    ) -> Result<BudgetAttemptAdmission> {
        self.authorize_budget_attempt_if_current(attempt, member, owner, lease, || true)
    }

    /// Orders a fresh grant against an additional caller-owned claim fence.
    /// `is_current` must be an I/O-free liveness check, not a new grant. A
    /// revoked claim rolls back the transaction; existing grant evidence
    /// remains readable and any already committed permit still needs its
    /// separate consumption-time liveness check.
    pub fn authorize_budget_attempt_if_current(
        &self,
        attempt: &BudgetAttempt,
        member: &BudgetMembership,
        owner: &str,
        lease: &BudgetBindingLease,
        is_current: impl FnOnce() -> bool,
    ) -> Result<BudgetAttemptAdmission> {
        attempt.validate()?;
        validate_id(owner)?;
        if attempt.namespace != member.namespace
            || attempt.root != member.root
            || attempt.conversation != member.conversation
            || !lease.matches(member, owner)
        {
            return Err(MezError::conflict(
                "budget admission native subject mismatch",
            ));
        }
        let mut connection = self.open_budget()?;
        let tx =
            match connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
                Ok(tx) => tx,
                Err(rusqlite::Error::SqliteFailure(code, _))
                    if matches!(
                        code.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) =>
                {
                    // Only failed BEGIN qualifies: no statement or commit from
                    // this invocation may have written. Reconcile exact existing
                    // evidence before describing absence; never recreate a permit.
                    lease.revalidate()?;
                    if let Some(outcome) = self.budget_attempt_admission(attempt)? {
                        if outcome.owner != owner {
                            return Err(MezError::conflict(
                                "budget admission original owner changed",
                            ));
                        }
                        return Ok(BudgetAttemptAdmission::PreviouslyAuthorized(outcome));
                    }
                    return Ok(BudgetAttemptAdmission::Held(
                        if self.budget_attempt_registration(attempt)? {
                            BudgetAdmissionHold::RegistrationOnly
                        } else {
                            BudgetAdmissionHold::StorageContention
                        },
                    ));
                }
                Err(error) => return Err(error.into()),
            };
        if namespace(&tx)? != attempt.namespace {
            return Err(MezError::conflict("budget admission namespace mismatch"));
        }
        if let Some(outcome) = read_admission(&tx, attempt)? {
            if outcome.owner != owner {
                return Err(MezError::conflict(
                    "budget admission original owner changed",
                ));
            }
            return Ok(BudgetAttemptAdmission::PreviouslyAuthorized(outcome));
        }
        let (original, phase) = membership::membership(&tx, &attempt.conversation)?
            .ok_or_else(|| MezError::conflict("budget admission membership unavailable"))?;
        let binding: Option<String> = tx
            .query_row(
                "SELECT owner FROM budget_bindings WHERE conversation=?1",
                [&attempt.conversation],
                |r| r.get(0),
            )
            .optional()?;
        if original != *member
            || phase != BudgetMembershipState::Active
            || binding.as_deref() != Some(owner)
        {
            return Err(MezError::conflict(
                "budget admission requires original active native binding",
            ));
        }
        lease.revalidate()?;
        if receipts::attempt_registration(&tx, attempt)? {
            return Ok(BudgetAttemptAdmission::Held(
                BudgetAdmissionHold::RegistrationOnly,
            ));
        }
        let projection = policy_projection::read_projection(&tx)?;
        let Some(defaults) = projection.admission_policy() else {
            return Ok(BudgetAttemptAdmission::Held(
                BudgetAdmissionHold::PolicyUnavailable,
            ));
        };
        let account = account(&tx, &attempt.root)?;
        let limits = BudgetLimits {
            input: account.input_override.resolve(defaults.input),
            output: account.output_override.resolve(defaults.output),
        };
        let input = limits.input.exhausted(account.known.input);
        let output = limits.output.exhausted(account.known.output);
        if input || output {
            return Ok(BudgetAttemptAdmission::Held(
                BudgetAdmissionHold::Exhausted { input, output },
            ));
        }
        if limits.requires_serial_inference()
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM budget_admissions WHERE root=?1 AND retired_receipt IS NULL)
                 OR EXISTS(SELECT 1 FROM budget_attempts WHERE root=?1 AND terminal=0)",
                [attempt.root.as_str()],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(BudgetAttemptAdmission::Held(
                BudgetAdmissionHold::OutstandingExposure,
            ));
        }
        // Count the union: a terminal receipt does not retire authorized work.
        let outstanding = receipts::outstanding_attempts(&tx)?;
        if outstanding >= MAX_OUTSTANDING_BUDGET_ATTEMPTS {
            return Ok(BudgetAttemptAdmission::Held(BudgetAdmissionHold::Capacity));
        }
        let outcome = BudgetAdmissionOutcome {
            namespace: attempt.namespace.clone(),
            attempt: attempt.id.clone(),
            root: attempt.root.clone(),
            conversation: attempt.conversation.clone(),
            owner: owner.into(),
            limits,
            known: account.known,
            revisions: BudgetAdmissionRevisions {
                projection: projection.revision,
                root_policy: account.policy_revision,
                accounting: account.accounting_revision,
            },
        };
        let body = encode(&outcome)?;
        receipts::register_attempt(&tx, attempt)?;
        tx.execute(
            "INSERT INTO budget_admissions(attempt,root,body) VALUES(?1,?2,?3)",
            params![attempt.id.as_str(), attempt.root.as_str(), body],
        )?;
        lease.revalidate()?;
        if !is_current() {
            return Err(MezError::conflict(
                "budget admission claim retired before grant",
            ));
        }
        tx.commit()?;
        Ok(BudgetAttemptAdmission::Authorized(BudgetSendPermit {
            outcome,
            lease: lease.clone(),
        }))
    }
}

pub(super) fn read_admission(
    connection: &Connection,
    attempt: &BudgetAttempt,
) -> Result<Option<BudgetAdmissionOutcome>> {
    let row: Option<(String, String)> = connection
        .query_row(
            "SELECT root,body FROM budget_admissions WHERE attempt=?1",
            [attempt.id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((root, body)) = row else {
        return Ok(None);
    };
    let outcome: BudgetAdmissionOutcome = decode(&body)?;
    validate_id(&outcome.owner)?;
    if !receipts::attempt_registration(connection, attempt)?
        || root != attempt.root.as_str()
        || outcome.root != attempt.root
        || outcome.attempt != attempt.id
        || outcome.namespace != attempt.namespace
        || outcome.conversation != attempt.conversation
    {
        return Err(MezError::conflict(
            "budget admission original evidence changed",
        ));
    }
    Ok(Some(outcome))
}
