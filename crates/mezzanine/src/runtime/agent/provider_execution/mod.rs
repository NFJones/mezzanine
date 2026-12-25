//! Runtime agent provider execution and completion helpers.
//!
//! This module owns provider turn execution, provider completion ingress,
//! assistant/progress context insertion, and execution settlement after a
//! model response. The surrounding runtime agent facade still owns shared
//! session state, while this module keeps provider-response control flow in
//! one focused implementation unit.

mod completion;
mod context;
mod inline_replay;
mod loop_control;
mod persistence;
mod recovery;
mod response_continuation;
mod result_apply;
mod result_apply_async;
mod worker;

pub(in crate::runtime::agent) use context::canonical_recovery_diagnostic;
pub(super) use context::provider_log_execution_group_id;
pub(crate) use persistence::execute_agent_provider_persistence_work;
pub(crate) use recovery::{ProviderFailureRecoveryDecision, decide_provider_failure_recovery};
pub(super) use response_continuation::ConfigContinuation;
pub(super) use response_continuation::MetadataContinuation;
pub(super) use response_continuation::RetainedSearchSuffix;
pub(in crate::runtime) use response_continuation::SearchSuffixWorkspace;
