//! Explicit user-task supersession at a checked chronological admission boundary.
//!
//! Live admission and qualified durable replay use the same task lifecycle.
//! The caller identifies the task root and complete new suffix; arbitrary user
//! or peer arrivals never select this port. Existing instructions retire before
//! the new prelude is appended. All mutations, including retirement, are atomic.

use super::*;
use crate::{ContextBlockRecord, ImportedExecutionEvent};

impl ReplayEpochContext {
    /// Admits an explicitly requested task, retiring the exact prior instruction
    /// scope through its actual lifecycle owner. `prompt_index` identifies the
    /// user instruction in the new suffix, including any preceding task prelude.
    /// Imported records and execution metadata retain their usual validation.
    /// Failure leaves source, protection, accounting and task witnesses unchanged.
    pub fn admit_instruction_task(
        &mut self,
        blocks: Vec<ContextBlock>,
        records: &[(usize, ContextBlockRecord)],
        execution: &[ImportedExecutionEvent],
        prompt_index: usize,
    ) -> AgentContextResult<()> {
        Self::validate_instruction_task_root(&blocks, prompt_index)?;
        *self =
            self.clone()
                .append_instruction_task(blocks, records, execution, prompt_index, None)?;
        Ok(())
    }

    /// Admits a task into an owned, unpublished candidate without cloning it
    /// for rollback. On failure the candidate is consumed and no replacement
    /// owner is returned. Use `admit_instruction_task` when retaining a live
    /// owner across failure is required.
    pub fn into_instruction_task(
        self,
        blocks: Vec<ContextBlock>,
        records: &[(usize, ContextBlockRecord)],
        execution: &[ImportedExecutionEvent],
        prompt_index: usize,
    ) -> AgentContextResult<Self> {
        Self::validate_instruction_task_root(&blocks, prompt_index)?;
        self.append_instruction_task(blocks, records, execution, prompt_index, None)
    }

    /// Replays one explicitly recorded task admission over the actual causal
    /// base. Every suffix block requires its original record; sequence hints
    /// cannot rewind source. The product must independently qualify the durable
    /// admission and its exact first suffix occurrence, never infer it from prose.
    /// This reconstructs only instruction lifecycle, never native completion,
    /// transport acknowledgment, task dispatch or provider execution.
    pub fn restore_instruction_task(
        &mut self,
        blocks: Vec<ContextBlock>,
        records: &[(usize, ContextBlockRecord)],
        execution: &[ImportedExecutionEvent],
        prompt_index: usize,
        sequences: &[(usize, ContextEventSequence)],
    ) -> AgentContextResult<()> {
        Self::validate_instruction_task_root(&blocks, prompt_index)?;
        *self = self.clone().append_instruction_task(
            blocks,
            records,
            execution,
            prompt_index,
            Some(sequences),
        )?;
        Ok(())
    }

    fn validate_instruction_task_root(
        blocks: &[ContextBlock],
        prompt_index: usize,
    ) -> AgentContextResult<()> {
        if blocks.get(prompt_index).is_none_or(|block| {
            block.source != ContextSourceKind::UserInstruction
                || block.placement != ContextPlacement::ConversationAppend
        }) {
            return Err(AgentContextError::new(
                "task admission requires an explicit user root",
            ));
        }
        Ok(())
    }

    /// Applies a root-validated task to an unpublished owner, retaining the
    /// stronger source accounting requirements of checked durable arrivals.
    fn append_instruction_task(
        mut self,
        blocks: Vec<ContextBlock>,
        records: &[(usize, ContextBlockRecord)],
        execution: &[ImportedExecutionEvent],
        prompt_index: usize,
        sequences: Option<&[(usize, ContextEventSequence)]>,
    ) -> AgentContextResult<Self> {
        let instructions = self
            .context()
            .chronology()
            .iter()
            .filter(|event| {
                event.retention() == ContextRetention::Exact
                    && instruction_event_can_complete(event)
            })
            .map(|event| event.sequence())
            .collect::<Vec<_>>();
        if !instructions.is_empty() {
            let task = self.begin_instruction_task()?;
            self.bind_instruction_occurrences(&task, &instructions)?;
            self.complete_instruction_task(&task)?;
        }
        let start = self.context().chronology().len();
        let conversation = self.conversation.clone();
        let mut body = self.into_owned_context();
        match sequences {
            Some(sequences) => {
                body.append_imported_replay_arrivals(blocks, records, execution, sequences)?;
            }
            None => {
                body = body.into_live_task_source(blocks, records, execution)?;
            }
        }
        let first = body.chronology()[start].record().occurrence_id();
        let prompt = body.chronology()[start + prompt_index]
            .record()
            .occurrence_id();
        let mut candidate = Self::from_owned_context(conversation, body)?;
        candidate
            .source_lifecycle
            .task_admissions
            .insert(prompt, first);
        candidate.validate_membership()?;
        Ok(candidate)
    }

    /// Descriptive original boundary for immutable source backing and export.
    /// Only actual admission methods populate this fact; checkpoint restoration
    /// does not reconstruct producer authority from blocks or labels.
    pub fn task_admission_start(
        &self,
        prompt: ContextBlockOccurrenceId,
    ) -> Option<ContextBlockOccurrenceId> {
        self.source_lifecycle.task_admissions.get(&prompt).copied()
    }
}
