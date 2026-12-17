//! Configured hook queues, transactions, and bounded results.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, atomic::AtomicBool};

use crate::integrations::hooks::{FocusedShellHookQueue, HookDefinition, HookExecutionResult};
use crate::runtime::AsyncHookEvent;
use crate::runtime::service_state::{
    PendingFocusedShellHookTransaction, PendingProgramHookContinuation,
};

/// Owns configured hooks and focused-shell hook execution state.
#[derive(Debug)]
pub(super) struct RuntimeHookState {
    definitions: Vec<HookDefinition>,
    focused_shell_queue: FocusedShellHookQueue,
    next_focused_shell_marker: u64,
    focused_shell_transactions: BTreeMap<String, PendingFocusedShellHookTransaction>,
    pending_program_continuations: BTreeSet<PendingProgramHookContinuation>,
    pub(super) retained_prompt_hooks:
        BTreeMap<String, crate::runtime::hook_pipeline::RetainedPromptHook>,
    audit_refused_program_result: Option<(AsyncHookEvent, Option<crate::MezError>)>,
    pub(super) pending_hook_audit: Option<Box<crate::runtime::hooks::PendingHookAudit>>,
    program_hook_launch_authority: Arc<AtomicBool>,
    focused_shell_results: Vec<HookExecutionResult>,
}

impl Default for RuntimeHookState {
    fn default() -> Self {
        Self {
            definitions: Vec::new(),
            focused_shell_queue: FocusedShellHookQueue::default(),
            next_focused_shell_marker: 1,
            focused_shell_transactions: BTreeMap::new(),
            pending_program_continuations: BTreeSet::new(),
            retained_prompt_hooks: BTreeMap::new(),
            audit_refused_program_result: None,
            pending_hook_audit: None,
            program_hook_launch_authority: Arc::new(AtomicBool::new(true)),
            focused_shell_results: Vec::new(),
        }
    }
}

impl RuntimeHookState {
    pub(super) fn definitions(&self) -> &[HookDefinition] {
        &self.definitions
    }

    pub(super) fn replace_definitions(&mut self, definitions: Vec<HookDefinition>) {
        self.definitions = definitions;
    }

    #[cfg(test)]
    pub(super) fn focused_shell_queue(&self) -> &FocusedShellHookQueue {
        &self.focused_shell_queue
    }

    pub(super) fn focused_shell_queue_mut(&mut self) -> &mut FocusedShellHookQueue {
        &mut self.focused_shell_queue
    }

    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub(super) fn replace_focused_shell_queue(&mut self, queue: FocusedShellHookQueue) {
        self.focused_shell_queue = queue;
    }

    pub(super) fn allocate_focused_shell_marker(&mut self) -> u64 {
        let marker = self.next_focused_shell_marker;
        self.next_focused_shell_marker = self.next_focused_shell_marker.saturating_add(1);
        marker
    }

    pub(super) fn focused_shell_transactions(
        &self,
    ) -> &BTreeMap<String, PendingFocusedShellHookTransaction> {
        &self.focused_shell_transactions
    }

    pub(super) fn focused_shell_transactions_mut(
        &mut self,
    ) -> &mut BTreeMap<String, PendingFocusedShellHookTransaction> {
        &mut self.focused_shell_transactions
    }

    pub(super) fn pending_program_continuations(
        &self,
    ) -> &BTreeSet<PendingProgramHookContinuation> {
        &self.pending_program_continuations
    }

    pub(super) fn pending_program_continuations_mut(
        &mut self,
    ) -> &mut BTreeSet<PendingProgramHookContinuation> {
        &mut self.pending_program_continuations
    }

    pub(super) fn audit_refused_program_result(
        &mut self,
    ) -> &mut Option<(AsyncHookEvent, Option<crate::MezError>)> {
        &mut self.audit_refused_program_result
    }

    pub(super) fn program_hook_launch_authority(&mut self) -> &mut Arc<AtomicBool> {
        &mut self.program_hook_launch_authority
    }

    pub(super) fn focused_shell_results(&self) -> &[HookExecutionResult] {
        &self.focused_shell_results
    }

    pub(super) fn focused_shell_results_mut(&mut self) -> &mut Vec<HookExecutionResult> {
        &mut self.focused_shell_results
    }
}
