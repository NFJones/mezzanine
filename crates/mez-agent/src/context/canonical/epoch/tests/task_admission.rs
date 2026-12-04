//! Live and qualified recorded task boundaries share exact lifecycle semantics.

use super::*;

/// A reference document may share a source family with a task prelude, but its
/// explicit neutral semantics do not give a new task authority to retire it.
#[test]
fn task_admission_preserves_exact_reference_events() {
    let mut body = owner().into_owned_context();
    for source in [
        ContextSourceKind::PersistedContextDocument,
        ContextSourceKind::LocalMessage,
    ] {
        body.append_reference_event(source, "exact reference", "original reference bytes")
            .unwrap();
    }
    let mut source = ReplayEpochContext::from_owned_context(
        ReplayConversationId::new("conversation-a").unwrap(),
        body,
    )
    .unwrap();
    let references = source.context().chronology().to_vec();
    source
        .admit_instruction_task(
            vec![ContextBlock::user_event("user prompt", "new task")],
            &[],
            &[],
            0,
        )
        .unwrap();
    assert_eq!(
        &source.context().chronology()[..references.len()],
        references
    );
    assert!(matches!(
        source
            .prepare_compaction(ReplayTailPolicy::new(1000, 0).unwrap())
            .unwrap(),
        ReplayCompactionPreparation::NoWork(ReplayCompactionNoWork::ProtectedPrefix)
    ));
}

/// Explicit task ownership permits local instructions to retire without
/// granting that lifecycle to ordinary neutral references of the same source.
#[test]
fn explicit_task_instruction_owner_can_retire_its_local_message() {
    let mut source = owner();
    let task = source.begin_instruction_task().unwrap();
    let sequence = source
        .append_instruction(
            &task,
            ContextBlock::reference_event(
                ContextSourceKind::LocalMessage,
                "explicit task instruction",
                "perform this task",
            ),
        )
        .unwrap();
    let original = source.context().chronology()[0].clone();
    assert_eq!(
        original.semantic_kind(),
        crate::ContextSemanticKind::TaskPrelude
    );
    source.complete_instruction_task(&task).unwrap();
    let completed = &source.context().chronology()[0];
    assert_eq!(completed.sequence(), sequence);
    assert_eq!(completed.block(), original.block());
    assert_eq!(completed.record(), original.record());
    assert_eq!(completed.retention(), ContextRetention::Summarizable);
}

/// Original live task input must be usable by immutable publication backing
/// after explicit supersession. It remains exact while active, and an unfinished
/// execution still stops the prefix at its own source boundary.
#[test]
fn live_task_supersession_makes_only_the_completed_instruction_prefix_backable() {
    let mut source = owner();
    source
        .admit_instruction_task(
            vec![ContextBlock::user_event("user prompt", "first live task")],
            &[],
            &[],
            0,
        )
        .unwrap();
    assert!(matches!(
        source
            .prepare_compaction(ReplayTailPolicy::new(1000, 0).unwrap())
            .unwrap(),
        ReplayCompactionPreparation::NoWork(ReplayCompactionNoWork::ProtectedPrefix)
    ));
    let group = ContextExecutionGroupId::new("unfinished-original-execution").unwrap();
    source
        .append_execution_events([ContextConversationAppend::assistant(
            "assistant",
            "still pending",
            group.clone(),
        )])
        .unwrap();
    source
        .admit_instruction_task(
            vec![ContextBlock::user_event("user prompt", "second live task")],
            &[],
            &[],
            0,
        )
        .unwrap();
    let frozen = plan(&source);
    assert_eq!(frozen.summary_input().len(), 1);
    assert_eq!(frozen.summary_input()[0].block().content, "first live task");
    assert!(source.context().execution_group_is_pending(&group));
    assert_eq!(
        source.context().chronology()[2].retention(),
        ContextRetention::Exact
    );
}

#[test]
fn recorded_task_admission_preserves_original_source_and_native_protection() {
    let mut body = owner().into_owned_context();
    body.append_user_event("user prompt", "original task")
        .unwrap();
    let mut base = ReplayEpochContext::from_owned_context(
        ReplayConversationId::new("conversation-a").unwrap(),
        body,
    )
    .unwrap();
    let group = ContextExecutionGroupId::new("still-pending-execution").unwrap();
    base.append_execution_events([ContextConversationAppend::assistant(
        "assistant",
        "actual pending execution",
        group.clone(),
    )])
    .unwrap();
    let suffix = vec![
        ContextBlock::task_prelude(
            ContextSourceKind::SkillInstruction,
            "new skill",
            "exact skill",
        ),
        ContextBlock::user_event("user prompt", "new task"),
    ];
    let start = base.context().chronology().len();
    let mut live = base.clone();
    live.admit_instruction_task(suffix.clone(), &[], &[], 1)
        .unwrap();
    live.validate_source_extension(&base).unwrap();
    let events = &live.context().chronology()[start..];
    let records = events
        .iter()
        .enumerate()
        .map(|(i, e)| (i, e.record()))
        .collect::<Vec<_>>();
    let sequences = events
        .iter()
        .enumerate()
        .map(|(i, e)| (i, e.sequence()))
        .collect::<Vec<_>>();
    let mut restored = ReplayEpochContext::from_checkpoint(
        ReplayConversationId::new("conversation-a").unwrap(),
        base.checkpoint().unwrap(),
        AgentContext::empty(),
    )
    .unwrap();
    restored
        .restore_instruction_task(suffix, &records, &[], 1, &sequences)
        .unwrap();
    restored.validate_source_extension(&base).unwrap();
    // Actual live admission and checked cold source can both supply immutable
    // publication backing; neither claims ordinary append acknowledgment.
    for (live, restored) in live
        .context()
        .chronology()
        .iter()
        .zip(restored.context().chronology())
    {
        assert_eq!(live.block(), restored.block());
        assert_eq!(live.record(), restored.record());
        assert_eq!(live.sequence(), restored.sequence());
        assert_eq!(live.retention(), restored.retention());
        assert_eq!(live.execution_group_id(), restored.execution_group_id());
        assert_eq!(live.provider_owner(), restored.provider_owner());
    }
    assert_eq!(
        restored.context().chronology()[0].retention(),
        ContextRetention::Summarizable
    );
    assert_eq!(
        restored.context().chronology()[start].retention(),
        ContextRetention::Exact
    );
    assert!(restored.context().execution_group_is_pending(&group));
    let root = events[1].record().occurrence_id();
    let first = events[0].record().occurrence_id();
    assert_eq!(restored.task_admission_start(root), Some(first));
    let moved = restored.clone().into_owned_context();
    assert_eq!(moved.replay_task_admission_start(root), Some(first));
    let reacquired = ReplayEpochContext::from_owned_context(
        ReplayConversationId::new("conversation-a").unwrap(),
        moved,
    )
    .unwrap();
    reacquired.validate_source_extension(&base).unwrap();
    let descriptive = ReplayEpochContext::from_checkpoint(
        ReplayConversationId::new("conversation-a").unwrap(),
        restored.checkpoint().unwrap(),
        AgentContext::empty(),
    )
    .unwrap();
    assert_eq!(descriptive.task_admission_start(root), None);
    assert!(descriptive.validate_source_extension(&base).is_err());
}

#[test]
fn recorded_task_admission_rejects_invalid_source_atomically_and_peer_cannot_retire() {
    let mut body = owner().into_owned_context();
    body.append_user_event("user prompt", "original task")
        .unwrap();
    let mut base = ReplayEpochContext::from_owned_context(
        ReplayConversationId::new("conversation-a").unwrap(),
        body,
    )
    .unwrap();
    let before = base.clone();
    assert!(
        base.restore_instruction_task(
            vec![ContextBlock::user_event("user prompt", "replacement")],
            &[],
            &[],
            0,
            &[],
        )
        .is_err()
    );
    assert_eq!(base, before);
    assert!(
        base.admit_instruction_task(
            vec![ContextBlock::reference_event(
                ContextSourceKind::PeerMessage,
                "user prompt",
                "replacement"
            )],
            &[],
            &[],
            0,
        )
        .is_err()
    );
    assert_eq!(base, before);
    // A genuine root passes initial validation. Reject the invalid suffix
    // after attempting instruction retirement, without publishing that change.
    let invalid_suffix = || {
        vec![
            ContextBlock::user_event("user prompt", "replacement"),
            ContextBlock::stable_instruction(
                ContextSourceKind::Configuration,
                "invalid",
                "not a suffix",
            ),
        ]
    };
    assert!(
        base.admit_instruction_task(invalid_suffix(), &[], &[], 0)
            .is_err()
    );
    assert_eq!(base, before);
    assert!(
        base.clone()
            .into_instruction_task(invalid_suffix(), &[], &[], 0)
            .is_err()
    );
    base.append_pending_peer("user prompt", "replacement")
        .unwrap();
    assert_eq!(
        base.context().chronology()[0].retention(),
        ContextRetention::Exact
    );
    let mut body = base.clone().into_owned_context();
    assert!(
        body.append_user_event("user prompt", "replacement")
            .is_err()
    );
    assert_eq!(body.chronology()[0].retention(), ContextRetention::Exact);
}
