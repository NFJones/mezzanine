//! Immutable root-budget membership registration payload.
//!
//! The value is serialized into the usage repository's membership record, so
//! its field set and serde shape are a persisted contract. Validation is pure:
//! it checks identity grammar and bounds only and never reads storage.

use crate::token_budget::BudgetRootId;

/// Immutable registration payload, retained through all publication phases.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetMembership {
    /// Accounting namespace the membership belongs to.
    pub namespace: String,
    /// Root the member conversation is attributed to.
    pub root: BudgetRootId,
    /// Member conversation identity.
    pub conversation: String,
    /// Parent conversation identity for a descendant, when one exists.
    pub parent: Option<String>,
    /// Operation identity that registered the membership.
    pub operation: String,
    /// Registration time in Unix seconds.
    pub started_at: u64,
    /// Whether the member predates durable coverage and needs confirmation.
    pub legacy_coverage_gap: bool,
}

/// One rejected membership registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetMembershipError {
    /// A namespace or operation identity is not a valid accounting identity.
    Identity,
    /// The conversation identity is malformed or too long.
    Conversation,
    /// The parent identity is malformed, too long, or names the member itself.
    Parent,
}

impl std::fmt::Display for BudgetMembershipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Identity => "invalid budget accounting identity",
            Self::Conversation => "budget conversation identity too long",
            Self::Parent => "invalid budget parent identity",
        })
    }
}

impl std::error::Error for BudgetMembershipError {}

impl BudgetMembership {
    /// Validates identity grammar and bounds before any publication side effect.
    pub fn validate(&self) -> Result<(), BudgetMembershipError> {
        if crate::token_budget::BudgetReceiptId::new(&self.namespace).is_err()
            || crate::token_budget::BudgetReceiptId::new(&self.operation).is_err()
        {
            return Err(BudgetMembershipError::Identity);
        }
        if crate::transcript::validate_conversation_id(&self.conversation).is_err()
            || self.conversation.len() > 256
        {
            return Err(BudgetMembershipError::Conversation);
        }
        if let Some(parent) = &self.parent
            && (crate::transcript::validate_conversation_id(parent).is_err()
                || parent == &self.conversation
                || parent.len() > 256)
        {
            return Err(BudgetMembershipError::Parent);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{BudgetMembership, BudgetMembershipError};
    use crate::token_budget::BudgetRootId;

    /// Builds one valid membership for validation tests.
    fn membership() -> BudgetMembership {
        BudgetMembership {
            namespace: "namespace-1".to_string(),
            root: BudgetRootId::new("root-1").unwrap(),
            conversation: "conversation-1".to_string(),
            parent: None,
            operation: "operation-1".to_string(),
            started_at: 1,
            legacy_coverage_gap: false,
        }
    }

    /// A well-formed membership validates, including a distinct parent.
    #[test]
    fn membership_accepts_valid_identities() {
        assert_eq!(membership().validate(), Ok(()));
        let mut child = membership();
        child.parent = Some("conversation-0".to_string());
        assert_eq!(child.validate(), Ok(()));
    }

    /// Malformed or self-referential identities are refused before publication.
    #[test]
    fn membership_rejects_malformed_identities() {
        let mut bad_namespace = membership();
        bad_namespace.namespace = "bad namespace".to_string();
        assert_eq!(
            bad_namespace.validate(),
            Err(BudgetMembershipError::Identity)
        );

        let mut bad_conversation = membership();
        bad_conversation.conversation = "bad conversation".to_string();
        assert_eq!(
            bad_conversation.validate(),
            Err(BudgetMembershipError::Conversation)
        );

        let mut self_parent = membership();
        self_parent.parent = Some(self_parent.conversation.clone());
        assert_eq!(self_parent.validate(), Err(BudgetMembershipError::Parent));
    }
}
