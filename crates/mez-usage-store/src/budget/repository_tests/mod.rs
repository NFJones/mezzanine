//! Real SQLite budget transactions, without runtime publication or adoption.

use super::*;
use crate::TokenUsageStore;
use membership::BudgetMembership;
use mez_agent::token_budget::{BudgetAttemptId, BudgetReceiptId, UsageSnapshot};
use receipts::{BudgetAttempt, BudgetAttemptPurpose, BudgetReceipt};
use rusqlite::params;
use serde_json::{from_str as decode, to_string as encode};

mod durability;
mod policy_projection;
mod receipt_invariants;
mod reconciliation;
mod reporting;
mod resolution;
mod settlement;
mod transactions;

struct Fixture {
    store: BudgetStore,
    ledger: TokenUsageStore,
    root: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("mez-budget-{}", crate::new_token_usage_event_id()));
        let ledger = TokenUsageStore::new(root.join("usage.sqlite"));
        ledger.initialize(100).unwrap();
        let store = BudgetStore::new(ledger.path());
        Self {
            store,
            ledger,
            root,
        }
    }

    fn member(&self, conversation: &str, parent: Option<&BudgetMembership>) -> BudgetMembership {
        BudgetMembership {
            namespace: self.store.budget_namespace().unwrap(),
            root: parent.map_or_else(
                || BudgetRootId::new(format!("root-{conversation}")).unwrap(),
                |p| p.root.clone(),
            ),
            conversation: conversation.into(),
            parent: parent.map(|p| p.conversation.clone()),
            operation: format!("publish-{conversation}"),
            started_at: 100,
            legacy_coverage_gap: false,
        }
    }

    fn active(&self, member: &BudgetMembership) {
        use BudgetMembershipState::{Active, Pending, Published};
        assert_eq!(
            self.store.prepare_budget_membership(member).unwrap(),
            Pending
        );
        for (expected, next) in [(Pending, Published), (Published, Active)] {
            assert_eq!(
                self.store
                    .advance_budget_membership(member, expected, next)
                    .unwrap(),
                next
            );
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).unwrap();
        assert!(!self.root.exists());
    }
}

fn attempt(member: &BudgetMembership, id: &str) -> BudgetAttempt {
    BudgetAttempt {
        namespace: member.namespace.clone(),
        id: BudgetAttemptId::new(id).unwrap(),
        root: member.root.clone(),
        conversation: member.conversation.clone(),
        model: mez_agent::ModelTokenUsageKey::new("fake", "offline"),
        purpose: BudgetAttemptPurpose::Execution,
        reporting_origin: None,
    }
}

fn receipt(
    attempt: &BudgetAttempt,
    id: &str,
    input: Option<u64>,
    output: Option<u64>,
    terminal: bool,
) -> BudgetReceipt {
    BudgetReceipt {
        id: BudgetReceiptId::new(id).unwrap(),
        attempt: attempt.clone(),
        snapshot: UsageSnapshot {
            input,
            output,
            terminal,
        },
        reporting: None,
    }
}
