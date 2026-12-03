//! Product boundary for the durable budget repository and transcript publication.

pub(crate) mod publication;
use super::{MezError, Result, TokenUsageStore};
use admission::{BudgetAdmissionOutcome, BudgetAdmissionWaitState, BudgetAttemptAdmission};
use membership::{BudgetMembership, BudgetMembershipState};
use mez_agent::token_budget::{BudgetReceiptId, BudgetRootId};
use mez_transcript_store::BudgetBindingLease;
use mez_usage_store::budget::BudgetStore;
pub(crate) use mez_usage_store::budget::{
    BudgetAccount, admission, membership, operations, policy_projection, receipts, reporting,
    retirement,
};
use operations::BudgetPolicyOperation;
use policy_projection::{
    BudgetPolicyProjection, BudgetPolicyPublication, BudgetPolicyPublicationOutcome,
};
use receipts::{BudgetAttempt, BudgetReceipt, BudgetReceiptOutcome, BudgetReceiptSettlement};
use retirement::BudgetExposureRetirement;

fn validate_id(value: &str) -> Result<()> {
    BudgetReceiptId::new(value)
        .map(|_| ())
        .map_err(|_| MezError::invalid_args("invalid budget accounting identity"))
}

// Product callers retain their existing diagnostic and retry classification.
macro_rules! budget_forward {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        impl TokenUsageStore {
            $(pub(crate) fn $name(&self, $($arg: $ty),*) -> Result<$ret> {
                self.budget_store().$name($($arg),*).map_err(Into::into)
            })*
        }
    };
}

impl TokenUsageStore {
    fn budget_store(&self) -> BudgetStore {
        BudgetStore::new(self.path())
    }

    #[cfg(test)]
    fn authorize_budget_attempt(
        &self,
        attempt: &BudgetAttempt,
        member: &BudgetMembership,
        owner: &str,
        lease: &BudgetBindingLease,
    ) -> Result<BudgetAttemptAdmission> {
        self.authorize_budget_attempt_if_current(attempt, member, owner, lease, || true)
    }

    #[cfg(test)]
    fn open_budget(&self) -> Result<rusqlite::Connection> {
        Ok(mez_usage_store::test_support::open_budget_fixture(
            self.path(),
        )?)
    }
}

budget_forward! {
    budget_namespace() -> String;
    budget_account(root: &BudgetRootId) -> BudgetAccount;
    prepare_budget_membership(member: &BudgetMembership) -> BudgetMembershipState;
    budget_membership(conversation: &str) -> Option<(BudgetMembership, BudgetMembershipState)>;
    advance_budget_membership(member: &BudgetMembership, expected: BudgetMembershipState, next: BudgetMembershipState) -> BudgetMembershipState;
    budget_binding_owner(member: &BudgetMembership) -> Option<String>;
    transfer_native_budget_binding(member: &BudgetMembership, owner: &str, previous: Option<&str>, lease: &BudgetBindingLease) -> ();
    claim_budget_binding(member: &BudgetMembership, owner: &str) -> bool;
    release_budget_binding(conversation: &str, owner: &str) -> bool;
    commit_budget_policy(operation: &BudgetPolicyOperation) -> BudgetAccount;
    budget_policy_projection() -> BudgetPolicyProjection;
    budget_policy_publication_outcome(id: &BudgetReceiptId) -> Option<BudgetPolicyPublicationOutcome>;
    begin_budget_policy_publication(operation: &BudgetPolicyPublication) -> BudgetPolicyPublicationOutcome;
    reconcile_budget_policy_publication(operation: &BudgetPolicyPublication, digest: &str) -> BudgetPolicyPublicationOutcome;
    budget_admission_wait_state(member: &BudgetMembership, owner: &str, lease: &BudgetBindingLease) -> BudgetAdmissionWaitState;
    claim_budget_activity(member: &BudgetMembership, owner: &str, lease: &BudgetBindingLease, claim: impl FnOnce()) -> BudgetAdmissionWaitState;
    budget_attempt_admission(attempt: &BudgetAttempt) -> Option<BudgetAdmissionOutcome>;
    authorize_budget_attempt_if_current(attempt: &BudgetAttempt, member: &BudgetMembership, owner: &str, lease: &BudgetBindingLease, is_current: impl FnOnce() -> bool) -> BudgetAttemptAdmission;
    budget_attempt_registration(attempt: &BudgetAttempt) -> bool;
    register_budget_attempt(attempt: &BudgetAttempt) -> bool;
    budget_receipt_outcome(receipt: &BudgetReceipt) -> Option<BudgetReceiptOutcome>;
    budget_receipt_settlement(receipt: &BudgetReceipt) -> Option<BudgetReceiptSettlement>;
    commit_budget_receipt(receipt: &BudgetReceipt) -> BudgetReceiptOutcome;
    commit_budget_retirement_receipt(receipt: &BudgetReceipt, retirement: &BudgetExposureRetirement) -> BudgetReceiptOutcome;
    budget_retirement_receipt_outcome(receipt: &BudgetReceipt, retirement: &BudgetExposureRetirement) -> Option<BudgetReceiptOutcome>;
}

#[cfg(test)]
mod tests;
