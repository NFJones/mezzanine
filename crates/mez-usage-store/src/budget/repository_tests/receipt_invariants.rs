use super::*;

/// Lost acknowledgements re-query the same receipt outcome, even after newer
/// receipts. Prefix/final observations and child expense charge the root once.
#[test]
fn budget_storage_receipt_replay_reopen_retention_and_partial_final_conserve() {
    let f = Fixture::new();
    let root = f.member("root", None);
    f.active(&root);
    let child = f.member("child", Some(&root));
    f.active(&child);
    let a = attempt(&child, "attempt-a");
    assert!(f.store.register_budget_attempt(&a).unwrap());
    assert!(!f.store.register_budget_attempt(&a).unwrap());
    let prefix = receipt(&a, "prefix", Some(10), Some(2), false);
    let first = f.store.commit_budget_receipt(&prefix).unwrap();
    let final_receipt = receipt(&a, "final", None, Some(5), true);
    let final_outcome = f.store.commit_budget_receipt(&final_receipt).unwrap();
    assert_eq!(
        final_outcome.known,
        UsageTotals {
            input: 10,
            output: 5
        }
    );
    let reopened = BudgetStore::new(f.ledger.path());
    assert_eq!(reopened.commit_budget_receipt(&prefix).unwrap(), first);
    assert_eq!(
        reopened.commit_budget_receipt(&final_receipt).unwrap(),
        final_outcome
    );
    let mut changed = prefix.clone();
    changed.snapshot.input = Some(11);
    assert!(reopened.commit_budget_receipt(&changed).is_err());
    let duplicate_final = receipt(&a, "new-receipt-same-final", None, Some(5), true);
    assert_eq!(
        reopened
            .commit_budget_receipt(&duplicate_final)
            .unwrap()
            .known,
        final_outcome.known
    );
    let connection = reopened.open_budget().unwrap();
    let stored: String = connection
        .query_row(
            "SELECT snapshot FROM budget_attempts WHERE id=?1",
            [a.id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    let stored: serde_json::Value = decode(&stored).unwrap();
    assert_eq!(stored["prefix"]["input"], 10);
    assert!(stored["terminal"]["input"].is_null());
    drop(connection);
    f.ledger.initialize(1000 * 86_400).unwrap();
    assert_eq!(reopened.commit_budget_receipt(&prefix).unwrap(), first);
    assert_eq!(
        reopened.budget_account(&root.root).unwrap().known,
        final_outcome.known
    );
    let zero = attempt(&root, "zero");
    reopened.register_budget_attempt(&zero).unwrap();
    let z = reopened
        .commit_budget_receipt(&receipt(&zero, "zero-receipt", Some(0), Some(0), true))
        .unwrap();
    assert_eq!(z.known, final_outcome.known);
}

/// SQLite refuses the last INSERT after both UPDATEs: transaction rollback must
/// leave root and prefix untouched so retry adopts only original bookkeeping.
#[test]
fn budget_storage_actual_sql_refusal_and_overflow_are_atomic() {
    let f = Fixture::new();
    let root = f.member("root", None);
    f.active(&root);
    let a = attempt(&root, "attempt");
    f.store.register_budget_attempt(&a).unwrap();
    let r = receipt(&a, "receipt", Some(10), Some(3), true);
    let connection = f.store.open_budget().unwrap();
    connection.execute_batch("CREATE TRIGGER refuse_budget BEFORE INSERT ON budget_receipts BEGIN SELECT RAISE(ABORT,'fixture refusal'); END;").unwrap();
    assert!(f.store.commit_budget_receipt(&r).is_err());
    assert_eq!(
        f.store.budget_account(&root.root).unwrap().known,
        UsageTotals::default()
    );
    connection
        .execute_batch("DROP TRIGGER refuse_budget;")
        .unwrap();
    assert_eq!(
        f.store.commit_budget_receipt(&r).unwrap().known,
        UsageTotals {
            input: 10,
            output: 3
        }
    );
    let b = attempt(&root, "overflow");
    f.store.register_budget_attempt(&b).unwrap();
    let mut before = f.store.budget_account(&root.root).unwrap();
    before.known.output = u64::MAX;
    connection
        .execute(
            "UPDATE budget_roots SET body=?1 WHERE id=?2",
            rusqlite::params![encode(&before).unwrap(), root.root.as_str()],
        )
        .unwrap();
    assert!(
        f.store
            .commit_budget_receipt(&receipt(&b, "overflow-receipt", Some(1), Some(1), true))
            .is_err()
    );
    assert_eq!(f.store.budget_account(&root.root).unwrap(), before);
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM budget_receipts WHERE id='overflow-receipt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn budget_storage_regression_provenance_and_missing_store_refuse_without_reset() {
    let f = Fixture::new();
    let root = f.member("root", None);
    f.active(&root);
    let a = attempt(&root, "attempt");
    f.store.register_budget_attempt(&a).unwrap();
    f.store
        .commit_budget_receipt(&receipt(&a, "prefix", Some(5), Some(3), false))
        .unwrap();
    let before = f.store.budget_account(&root.root).unwrap();
    assert!(
        f.store
            .commit_budget_receipt(&receipt(&a, "regression", Some(6), Some(2), true))
            .is_err()
    );
    let mut foreign = receipt(&a, "foreign", Some(6), Some(4), true);
    foreign.attempt.conversation = "other".into();
    assert!(f.store.commit_budget_receipt(&foreign).is_err());
    assert_eq!(f.store.budget_account(&root.root).unwrap(), before);
    let missing_path = f.root.join("missing.sqlite");
    assert!(BudgetStore::new(&missing_path).budget_namespace().is_err());
    assert!(!missing_path.exists());
    let connection = f.store.open_budget().unwrap();
    connection
        .pragma_update(None, "user_version", crate::SCHEMA_VERSION + 1)
        .unwrap();
    assert!(f.store.budget_account(&root.root).is_err());
}

/// Policy edits are absolute, independently authored and exactly replayable;
/// invalid second values cannot partly install a first value or clear expense.
#[test]
fn budget_storage_policy_reopen_replay_and_invalid_second_field_are_atomic() {
    use mez_agent::token_budget::TokenLimit;
    use operations::BudgetPolicyOperation;
    let f = Fixture::new();
    let root = f.member("root", None);
    f.active(&root);
    let a = attempt(&root, "a");
    f.store.register_budget_attempt(&a).unwrap();
    f.store
        .commit_budget_receipt(&receipt(&a, "expense", Some(10), Some(4), true))
        .unwrap();
    let first = BudgetPolicyOperation {
        id: "policy-one".into(),
        namespace: root.namespace.clone(),
        root: root.root.clone(),
        input: Some(BudgetOverride::Explicit(TokenLimit::Limited(10))),
        output: Some(BudgetOverride::Explicit(TokenLimit::Unlimited)),
    };
    let original = f.store.commit_budget_policy(&first).unwrap();
    let second = BudgetPolicyOperation {
        id: "policy-two".into(),
        input: Some(BudgetOverride::Inherit),
        output: None,
        ..first.clone()
    };
    let latest = f.store.commit_budget_policy(&second).unwrap();
    assert_eq!(latest.known, original.known);
    assert_eq!(latest.input_override, BudgetOverride::Inherit);
    assert_eq!(
        latest.output_override,
        BudgetOverride::Explicit(TokenLimit::Unlimited)
    );
    let reopened = BudgetStore::new(f.ledger.path());
    assert_eq!(reopened.commit_budget_policy(&first).unwrap(), original);
    assert_eq!(reopened.budget_account(&root.root).unwrap(), latest);
    let mut invalid = second.clone();
    invalid.id = "invalid".into();
    invalid.input = Some(BudgetOverride::Explicit(TokenLimit::Limited(20)));
    invalid.output = Some(BudgetOverride::Explicit(TokenLimit::Limited(u64::MAX)));
    assert!(reopened.commit_budget_policy(&invalid).is_err());
    assert_eq!(reopened.budget_account(&root.root).unwrap(), latest);
    let mut changed = first.clone();
    changed.input = Some(BudgetOverride::Inherit);
    assert!(reopened.commit_budget_policy(&changed).is_err());
}
