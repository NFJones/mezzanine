//! Offline work-count probe for the production prompt-history reader.

use super::*;
use crate::runtime::control::context::{
    RuntimeAgentHistoryEpochInputs, RuntimeAgentHistoryEpochWork, RuntimeAgentPromptHistoryWork,
    execute_runtime_agent_prompt_history_work,
};

/// Captures separate first-use and repeat observations. Timing is diagnostic,
/// not a threshold; a faster reader may legitimately decode fewer rows.
#[test]
fn prompt_history_scaling_observation() {
    use mez_transcript_store::transcript_decode_count;
    use std::time::Instant;

    for count in [32usize, 320] {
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
        let archive_bytes = std::fs::metadata(path).unwrap().len();
        let inputs = RuntimeAgentPromptHistoryWork {
            frozen_replay: None,
            memory_blocks: Vec::new(),
            transcript_work: Some(RuntimeAgentHistoryEpochWork {
                pending_capture_error: None,
                store,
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
            // A legacy handoff check and the validated latest-window read may
            // each scan this archive once, but tail selection needs no reread.
            assert!(
                decoded <= 2 * count as u64,
                "{phase}: {decoded} decodes for {count} rows"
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
    }
}
