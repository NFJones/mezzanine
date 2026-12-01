use super::*;

/// A child cannot run on pending ancestry or change an existing root. Publication
/// recovery returns exact current phase without restarting the operation.
#[test]
fn budget_storage_membership_phases_namespace_and_immutable_ancestry() {
    let f = Fixture::new();
    let root = f.member("root", None);
    let child = f.member("child", Some(&root));
    assert!(f.store.prepare_budget_membership(&child).is_err());
    assert_eq!(
        f.store.prepare_budget_membership(&root).unwrap(),
        BudgetMembershipState::Pending
    );
    assert!(
        f.store
            .register_budget_attempt(&attempt(&root, "too-early"))
            .is_err()
    );
    assert!(
        f.store
            .advance_budget_membership(
                &root,
                BudgetMembershipState::Pending,
                BudgetMembershipState::Active
            )
            .is_err()
    );
    for (expected, next) in [
        (
            BudgetMembershipState::Pending,
            BudgetMembershipState::Published,
        ),
        (
            BudgetMembershipState::Published,
            BudgetMembershipState::Active,
        ),
    ] {
        f.store
            .advance_budget_membership(&root, expected, next)
            .unwrap();
    }
    assert_eq!(
        f.store.prepare_budget_membership(&root).unwrap(),
        BudgetMembershipState::Active
    );
    f.active(&child);
    let nested = f.member("nested", Some(&child));
    f.active(&nested);
    assert_eq!(
        f.store.budget_membership("nested").unwrap().unwrap().0.root,
        root.root
    );
    let mut changed = child.clone();
    changed.root = BudgetRootId::new("foreign").unwrap();
    assert!(f.store.prepare_budget_membership(&changed).is_err());
    let mut changed = root.clone();
    changed.parent = Some(child.conversation.clone());
    assert!(f.store.prepare_budget_membership(&changed).is_err());
    let mut foreign = f.member("foreign", None);
    foreign.namespace = "other-namespace".into();
    assert!(f.store.prepare_budget_membership(&foreign).is_err());
    assert!(f.store.budget_membership("foreign").unwrap().is_none());
    assert_eq!(
        f.store.budget_account(&root.root).unwrap().known,
        UsageTotals::default()
    );
}

#[test]
fn budget_storage_binding_is_exact_exclusive_and_has_no_age_reclamation() {
    let f = Fixture::new();
    let root = f.member("root", None);
    f.store.prepare_budget_membership(&root).unwrap();
    assert!(f.store.claim_budget_binding(&root, "owner-a").is_err());
    f.store
        .advance_budget_membership(
            &root,
            BudgetMembershipState::Pending,
            BudgetMembershipState::Published,
        )
        .unwrap();
    assert!(f.store.claim_budget_binding(&root, "owner-a").unwrap());
    assert!(!f.store.claim_budget_binding(&root, "owner-a").unwrap());
    assert!(f.store.claim_budget_binding(&root, "owner-b").is_err());
    assert!(f.store.release_budget_binding("root", "owner-b").is_err());
    assert!(f.store.release_budget_binding("root", "owner-a").unwrap());
    assert!(!f.store.release_budget_binding("root", "owner-a").unwrap());
    assert!(f.store.claim_budget_binding(&root, "owner-b").unwrap());
    assert!(f.store.release_budget_binding("root", "owner-a").is_err());
}

/// Independent off-actor workers serialize their root updates through SQLite,
/// not a process-local counter that would lose one participant's expense.
#[test]
fn budget_storage_concurrent_original_receipts_sum_once() {
    let f = Fixture::new();
    let root = f.member("root", None);
    f.active(&root);
    let a = attempt(&root, "a");
    let b = attempt(&root, "b");
    f.store.register_budget_attempt(&a).unwrap();
    f.store.register_budget_attempt(&b).unwrap();
    let r1 = receipt(&a, "one", Some(7), Some(2), true);
    let r2 = receipt(&b, "two", Some(9), Some(3), true);
    let s1 = f.store.clone();
    let s2 = f.store.clone();
    let one = std::thread::spawn(move || s1.commit_budget_receipt(&r1));
    let two = std::thread::spawn(move || s2.commit_budget_receipt(&r2));
    one.join().unwrap().unwrap();
    two.join().unwrap().unwrap();
    assert_eq!(
        f.store.budget_account(&root.root).unwrap().known,
        UsageTotals {
            input: 16,
            output: 5
        }
    );
}
