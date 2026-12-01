use super::*;

/// Migration rolls back a colliding object rather than adopting an arbitrary
/// similarly named table, and retains the budget namespace on later opens.
#[test]
fn budget_storage_schema14_upgrade_and_collision_preserve_original_data() {
    let f = Fixture::new();
    let connection = f.ledger.open().unwrap();
    crate::remove_empty_budget_schema_for_legacy_fixture(&connection);
    connection.execute_batch("PRAGMA user_version=14; CREATE TABLE budget_roots(collision TEXT); INSERT INTO budget_roots VALUES('sentinel');").unwrap();
    assert!(f.ledger.initialize(100).is_err());
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 14);
    let sentinel: String = connection
        .query_row("SELECT collision FROM budget_roots", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sentinel, "sentinel");
    assert!(
        connection
            .prepare("SELECT * FROM budget_namespace")
            .is_err()
    );
    connection
        .execute_batch("DROP TABLE budget_roots;")
        .unwrap();
    f.ledger.initialize(100).unwrap();
    let namespace = f.store.budget_namespace().unwrap();
    f.ledger.initialize(100).unwrap();
    assert_eq!(f.store.budget_namespace().unwrap(), namespace);
}

/// Exit immediately after COMMIT, before returning an acknowledgement to the
/// parent. Reopening must recover the same outcome and charge once. This is an
/// actual abrupt process exit, not a power-loss or runtime-restart qualification.
#[test]
fn budget_storage_receipt_commit_before_process_exit_reopens_once() {
    const CHILD_STORE: &str = "MEZ_TEST_BUDGET_COMMIT_EXIT_STORE";
    let module = module_path!().split_once("::").unwrap().1;
    let selector =
        format!("{module}::budget_storage_receipt_commit_before_process_exit_reopens_once");
    if let Some(path) = std::env::var_os(CHILD_STORE) {
        let store = BudgetStore::new(std::path::PathBuf::from(path));
        let member = store.budget_membership("root").unwrap().unwrap().0;
        let original = attempt(&member, "crash-attempt");
        store
            .commit_budget_receipt(&receipt(
                &original,
                "crash-receipt",
                Some(17),
                Some(6),
                true,
            ))
            .unwrap();
        std::process::exit(77);
    }
    let f = Fixture::new();
    let member = f.member("root", None);
    f.active(&member);
    let original = attempt(&member, "crash-attempt");
    f.store.register_budget_attempt(&original).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &selector, "--quiet"])
        .env(CHILD_STORE, f.ledger.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(77));
    let reopened = BudgetStore::new(f.ledger.path());
    let original_receipt = receipt(&original, "crash-receipt", Some(17), Some(6), true);
    let first = reopened
        .budget_receipt_outcome(&original_receipt)
        .unwrap()
        .unwrap();
    assert_eq!(first.accounting_revision, 1);
    assert_eq!(
        first.known,
        UsageTotals {
            input: 17,
            output: 6
        }
    );
    assert_eq!(
        reopened.commit_budget_receipt(&original_receipt).unwrap(),
        first
    );
    assert_eq!(
        reopened.budget_account(&member.root).unwrap().known,
        first.known
    );
}
