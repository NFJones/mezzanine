//! Offline work-count probe for the production prompt-history reader.

use super::*;
use crate::runtime::control::context::{
    RuntimeAgentHistoryEpochInputs, RuntimeAgentHistoryEpochWork, RuntimeAgentPromptHistoryWork,
    execute_runtime_agent_prompt_history_work,
};

/// Lookup indices must refer to the final projection. A checked raw replay
/// owner supersedes cached memory; without one, memory still supplies lookups.
#[test]
fn prompt_history_lookup_indexes_the_final_merged_projection() {
    use crate::runtime::control::{AGENT_PLAN_MODE_CONTEXT_LABEL, TASK_ENVIRONMENT_SNAPSHOT_LABEL};
    use mez_agent::ContextSourceKind::{Configuration, McpCatalogSnapshot, Policy};
    use mez_agent::{ContextBlock, TranscriptContextEvent};

    let directory = Directory::new();
    let store = AgentTranscriptStore::new(&directory.0);
    let conversation = "history-lookups";
    let snapshot =
        TranscriptContextEvent::environment_snapshot("environment_state=unavailable").unwrap();
    store
        .append(&TranscriptEntry {
            conversation_id: conversation.into(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::System,
            turn_id: "snapshot-turn".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: snapshot.to_transcript_content(),
        })
        .unwrap();
    let memory_blocks = vec![
        ContextBlock::reference_event(Configuration, TASK_ENVIRONMENT_SNAPSHOT_LABEL, "old env"),
        ContextBlock::reference_event(McpCatalogSnapshot, "old catalog label", "old catalog"),
        ContextBlock::reference_event(Policy, AGENT_PLAN_MODE_CONTEXT_LABEL, "old plan"),
        ContextBlock::reference_event(Policy, AGENT_PLAN_MODE_CONTEXT_LABEL, "latest plan"),
        ContextBlock::reference_event(Configuration, AGENT_PLAN_MODE_CONTEXT_LABEL, "not policy"),
    ];
    let memory_only = execute_runtime_agent_prompt_history_work(RuntimeAgentPromptHistoryWork {
        frozen_replay: None,
        memory_blocks: memory_blocks.clone(),
        transcript_work: None,
    })
    .unwrap();
    let lookup = memory_only.prompt_history_lookup.unwrap();
    assert_eq!(memory_only.blocks, memory_blocks);
    assert_eq!(lookup.environment, Some(0));
    assert_eq!(lookup.mcp_catalog, Some(1));
    assert_eq!(lookup.plan_mode, Some(3));

    let history = execute_runtime_agent_prompt_history_work(RuntimeAgentPromptHistoryWork {
        frozen_replay: None,
        memory_blocks,
        transcript_work: Some(RuntimeAgentHistoryEpochWork {
            pending_capture_error: None,
            store,
            inputs: RuntimeAgentHistoryEpochInputs {
                pane_id: "%1".into(),
                conversation_id: conversation.into(),
                ephemeral_source_entries: None,
                active_entries: Some(1),
                pending_entries: Default::default(),
            },
        }),
    })
    .unwrap();
    let lookup = history.prompt_history_lookup.unwrap();
    assert_eq!(history.blocks.len(), 1);
    assert_eq!(lookup.environment, Some(0));
    assert_eq!(history.blocks[0].content, "environment_state=unavailable");
    assert_eq!(lookup.mcp_catalog, None);
    assert_eq!(lookup.plan_mode, None);
}

/// Captures separate first-use and repeat observations. Timing is diagnostic,
/// not a threshold; a faster reader may legitimately decode fewer rows.
#[test]
fn prompt_history_scaling_observation() {
    use mez_transcript_store::transcript_decode_count;
    use std::time::Instant;

    for (count, fits_cache) in [(32usize, true), (320, true), (640, false)] {
        let directory = Directory::new();
        let store = AgentTranscriptStore::new(&directory.0);
        let conversation = "history-scaling";
        let rows = (1..=count as u64)
            .map(|sequence| TranscriptEntry {
                conversation_id: conversation.into(),
                sequence,
                created_at_unix_seconds: sequence,
                role: TranscriptRole::User,
                turn_id: format!("turn-{sequence:04}"),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: format!("{sequence:04}: {}", "generated history ".repeat(32)),
            })
            .collect::<Vec<_>>();
        store.append_many(&rows).unwrap();
        let path = store.transcript_path(conversation).unwrap();
        let archive_bytes = std::fs::metadata(&path).unwrap().len();
        let inputs = RuntimeAgentPromptHistoryWork {
            frozen_replay: None,
            memory_blocks: Vec::new(),
            transcript_work: Some(RuntimeAgentHistoryEpochWork {
                pending_capture_error: None,
                store: store.clone(),
                inputs: RuntimeAgentHistoryEpochInputs {
                    pane_id: "%1".into(),
                    conversation_id: conversation.into(),
                    ephemeral_source_entries: None,
                    active_entries: Some(count),
                    pending_entries: Default::default(),
                },
            }),
        };
        for phase in ["first", "repeat"] {
            // Read the thread-local counter on the same thread as the real
            // worker function. Exclude fixture writes and input cloning.
            let work = inputs.clone();
            let before = transcript_decode_count();
            let started = Instant::now();
            let history = execute_runtime_agent_prompt_history_work(work).unwrap();
            let elapsed = started.elapsed();
            let decoded = transcript_decode_count() - before;
            // A repeat read still compares current bytes. The oversized case
            // keeps the normal streaming decode path on every read.
            let expected_decodes = if phase == "repeat" && fits_cache {
                0
            } else {
                count as u64
            };
            assert!(
                decoded == expected_decodes,
                "{phase}: {decoded} decodes for {count} rows, expected {expected_decodes}"
            );
            history.records.ensure_valid().unwrap();
            assert_eq!(history.blocks.len(), count);
            assert!(
                history
                    .blocks
                    .iter()
                    .zip(&rows)
                    .all(|(block, row)| block.content == row.content)
            );
            eprintln!(
                "PROMPT_HISTORY phase={phase} rows={count} archive_bytes={archive_bytes} decoded_rows={decoded} elapsed_us={}",
                elapsed.as_micros()
            );
        }

        if fits_cache {
            let mut inputs = inputs;
            let appended = TranscriptEntry {
                sequence: count as u64 + 1,
                turn_id: "appended-turn".into(),
                content: "one new prompt".into(),
                ..rows.last().unwrap().clone()
            };
            store.append(&appended).unwrap();
            inputs
                .transcript_work
                .as_mut()
                .unwrap()
                .inputs
                .active_entries = Some(count + 1);
            let before = transcript_decode_count();
            let history = execute_runtime_agent_prompt_history_work(inputs.clone()).unwrap();
            assert_eq!(transcript_decode_count() - before, 1);
            history.records.ensure_valid().unwrap();
            assert_eq!(history.blocks.len(), count + 1);
            assert_eq!(history.blocks.last().unwrap().content, appended.content);

            let original = std::fs::read_to_string(&path).unwrap();
            let changed = original.replacen("generated history", "published history", 1);
            assert_ne!(original, changed);
            assert_eq!(original.len(), changed.len());
            std::fs::write(&path, changed).unwrap();
            let before = transcript_decode_count();
            let history = execute_runtime_agent_prompt_history_work(inputs).unwrap();
            assert_eq!(transcript_decode_count() - before, count as u64 + 1);
            history.records.ensure_valid().unwrap();
            assert_eq!(history.blocks.len(), count + 1);
            assert_eq!(
                history.blocks[0].content,
                rows[0]
                    .content
                    .replacen("generated history", "published history", 1)
            );
        }
    }
}
