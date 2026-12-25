//! Durable terminal handoff proof, failure, and restart regressions.

use super::*;

/// Existing selective history may cover a later group while an earlier raw
/// group remains raw. Historical inspection preserves its ordered description,
/// but receipt validation cannot publish the missing selective replacement.
#[test]
fn terminal_handoff_inserts_before_prior_selective_range() {
    let (store, rows) = fixture();
    store.append_many(&rows[..2]).unwrap();
    store
        .install_legacy_compaction_ranges_fixture(
            "handoff-conversation",
            0,
            "",
            vec![AgentCompactionRange {
                first_sequence: 2,
                through_sequence: 2,
                summary: "already durable".into(),
            }],
        )
        .unwrap();
    let baseline = store.compaction_epoch("handoff-conversation").unwrap();
    let content = TerminalCompactionHandoff {
        baseline,
        replacements: vec![TerminalCompactionReplacement {
            summary_record: None,
            sources: vec![rows[0].content.clone()],
            summary: "new earlier summary".into(),
        }],
    }
    .to_content()
    .unwrap();
    store.append(&row(3, content)).unwrap();
    let before = store.inspect("handoff-conversation").unwrap();
    let original = store.compaction_epoch("handoff-conversation").unwrap();
    let epoch = fork_terminal_projection("handoff-conversation", &before, original.clone())
        .unwrap()
        .unwrap();
    assert_eq!(
        epoch
            .ranges
            .iter()
            .map(|range| range.summary.as_str())
            .collect::<Vec<_>>(),
        vec!["new earlier summary", "already durable"]
    );
    let error = store
        .validate_terminal_compaction_handoffs("handoff-conversation")
        .unwrap_err();
    assert!(error.message().contains("normalization"), "{error}");
    assert_eq!(
        store.compaction_epoch("handoff-conversation").unwrap(),
        original
    );
    assert_eq!(store.inspect("handoff-conversation").unwrap(), before);
}

/// Creates independent occurrence-bearing source and a terminal certificate.
fn fixture() -> (AgentTranscriptStore, Vec<TranscriptEntry>) {
    let root = std::env::temp_dir().join(format!("mez-handoff-{}", rand::random::<u64>()));
    let store = AgentTranscriptStore::new(root);
    let source = |group: &str| {
        TranscriptContextEvent::execution_block_with_metadata(
            mez_agent::ContextSourceKind::TranscriptAssistant,
            "same label",
            "identical text",
            mez_agent::ContextExecutionGroupId::new(group).unwrap(),
            1,
            None,
        )
        .unwrap()
        .to_transcript_content()
    };
    let sources = vec![source("first"), source("second")];
    let handoff = TerminalCompactionHandoff {
        baseline: None,
        replacements: sources
            .iter()
            .enumerate()
            .map(|(index, source)| TerminalCompactionReplacement {
                summary_record: None,
                sources: vec![source.clone()],
                summary: format!("summary-{index}"),
            })
            .collect(),
    };
    let mut rows = sources
        .into_iter()
        .enumerate()
        .map(|(index, content)| row(index as u64 + 1, content))
        .collect::<Vec<_>>();
    rows.push(row(3, handoff.to_content().unwrap()));
    (store, rows)
}

/// Constructs a canonical audit row with stable conversation ownership.
fn row(sequence: u64, content: String) -> TranscriptEntry {
    TranscriptEntry {
        conversation_id: "handoff-conversation".into(),
        sequence,
        created_at_unix_seconds: 1,
        role: TranscriptRole::System,
        turn_id: "terminal-turn".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content,
    }
}

/// Repeated text is not occurrence identity. Two groups remain independently
/// anchored. Repeating a fully committed historical append after reopening
/// settles its original promise without republishing or admitting model replay.
#[test]
fn repeated_text_reopens_with_exactly_one_summary_per_group() {
    let (store, rows) = fixture();
    for entry in &rows {
        store.append(entry).unwrap();
    }
    let historical = fork_terminal_projection("handoff-conversation", &rows, None)
        .unwrap()
        .unwrap();
    store
        .install_legacy_compaction_fixture(historical.clone())
        .unwrap();
    let before = store.inspect("handoff-conversation").unwrap();
    let reopened = AgentTranscriptStore::new(store.root());
    reopened.append_many(&rows).unwrap();
    let epoch = reopened
        .compaction_epoch("handoff-conversation")
        .unwrap()
        .unwrap();
    assert_eq!(epoch.ranges.len(), 2);
    assert_eq!(epoch.ranges[0].summary, "summary-0");
    assert_eq!(epoch.ranges[1].summary, "summary-1");
    assert_eq!(epoch, historical);
    reopened
        .validate_terminal_compaction_handoffs("handoff-conversation")
        .unwrap();
    assert!(
        reopened
            .lock_resume_replay_snapshot("handoff-conversation", true)
            .err()
            .unwrap()
            .message()
            .contains("normalization")
    );
    assert_eq!(reopened.inspect("handoff-conversation").unwrap(), before);
}

/// A crash after raw append but before epoch publication retains the exact
/// receipt. Restart retains unsupported selective intent without publishing.
/// A genuine historical successor can later discharge that original append.
#[test]
fn failed_publication_recovers_through_exact_append_receipt() {
    let (store, rows) = fixture();
    store.accept_append_receipt(&rows, 1).unwrap();
    let error = store.append_many(&rows).unwrap_err();
    assert!(error.message().contains("normalization"), "{error}");
    assert_eq!(store.inspect("handoff-conversation").unwrap(), rows);
    assert!(
        store
            .compaction_epoch("handoff-conversation")
            .unwrap()
            .is_none()
    );
    assert_eq!(store.pending_append_receipts().unwrap(), vec![rows.clone()]);
    let reopened = AgentTranscriptStore::new(store.root());
    let scoped_recovery = || {
        reopened
            .recover_scoped_append_receipts_for_startup(
                "$1",
                &Default::default(),
                Default::default(),
            )
            .unwrap()
    };
    for _ in 0..2 {
        let error = reopened.recover_append_receipts().unwrap_err();
        assert!(error.message().contains("normalization"), "{error}");
        let failures = scoped_recovery();
        let error = &failures["handoff-conversation"];
        assert!(error.message().contains("normalization"), "{error}");
        assert_eq!(
            reopened.pending_append_receipts().unwrap(),
            vec![rows.clone()]
        );
        assert_eq!(reopened.inspect("handoff-conversation").unwrap(), rows);
        assert!(
            reopened
                .compaction_epoch("handoff-conversation")
                .unwrap()
                .is_none()
        );
    }
    reopened
        .install_legacy_compaction_ranges_fixture(
            "handoff-conversation",
            3,
            "historical prefix successor",
            Vec::new(),
        )
        .unwrap();
    let successor = reopened.compaction_epoch("handoff-conversation").unwrap();
    assert!(scoped_recovery().is_empty());
    assert!(reopened.pending_append_receipts().unwrap().is_empty());
    assert_eq!(
        reopened.compaction_epoch("handoff-conversation").unwrap(),
        successor
    );
    assert_eq!(reopened.inspect("handoff-conversation").unwrap(), rows);
}

/// Partial append cannot publish a selective epoch referencing its missing
/// suffix. Exact receipt recovery may finish its own audit rows but retains the
/// receipt until a supported historical successor already covers the witness.
#[test]
fn partial_append_preserves_old_authority_until_receipt_recovery() {
    let (store, rows) = fixture();
    store.accept_append_receipt(&rows, 1).unwrap();
    store.fail_transcript_append_after_first();
    assert!(store.append_many(&rows).is_err());
    assert_eq!(store.inspect("handoff-conversation").unwrap().len(), 1);
    assert!(
        store
            .compaction_epoch("handoff-conversation")
            .unwrap()
            .is_none()
    );
    let reopened = AgentTranscriptStore::new(store.root());
    let error = reopened.recover_append_receipts().unwrap_err();
    assert!(error.message().contains("normalization"), "{error}");
    assert_eq!(reopened.inspect("handoff-conversation").unwrap(), rows);
    assert_eq!(
        reopened.pending_append_receipts().unwrap(),
        vec![rows.clone()]
    );
    assert!(
        reopened
            .compaction_epoch("handoff-conversation")
            .unwrap()
            .is_none()
    );
    reopened
        .install_legacy_compaction_ranges_fixture(
            "handoff-conversation",
            3,
            "historical prefix successor",
            Vec::new(),
        )
        .unwrap();
    let successor = reopened.compaction_epoch("handoff-conversation").unwrap();
    reopened.recover_append_receipts().unwrap();
    assert!(reopened.pending_append_receipts().unwrap().is_empty());
    assert_eq!(
        reopened.compaction_epoch("handoff-conversation").unwrap(),
        successor
    );
    assert_eq!(reopened.inspect("handoff-conversation").unwrap(), rows);
}

/// A real sidecar-before-marker failure cannot discharge terminal append
/// ownership merely because its source is covered. Recovery retains the exact
/// journal until the original immutable prefix proposal repairs its marker.
#[test]
fn terminal_handoff_settlement_requires_durable_epoch_marker() {
    let (store, rows) = fixture();
    store.accept_append_receipt(&rows, 1).unwrap();
    for entry in &rows {
        store.append(entry).unwrap();
    }
    let mut successor = AgentCompactionEpoch {
        summary_records: None,
        version: 1,
        conversation_id: "handoff-conversation".into(),
        through_sequence: 3,
        summary: "historical complete successor".into(),
        ranges: Vec::new(),
    };
    successor.allocate_summary_records().unwrap();
    store.fail_next_compaction_epoch_before_marker();
    assert!(
        store
            .save_compaction_projection(successor.clone(), None, None)
            .is_err()
    );
    assert!(
        !store
            .compaction_epoch_marker_is_committed("handoff-conversation")
            .unwrap()
    );
    let path = store
        .root()
        .join("handoff-conversation")
        .join("compaction-epoch.json");
    let original = std::fs::read(&path).unwrap();
    let reopened = AgentTranscriptStore::new(store.root());
    for _ in 0..2 {
        let error = reopened.recover_append_receipts().unwrap_err();
        assert!(error.message().contains("marker"), "{error}");
        assert_eq!(
            reopened.pending_append_receipts().unwrap(),
            vec![rows.clone()]
        );
        assert_eq!(reopened.inspect("handoff-conversation").unwrap(), rows);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(
            !reopened
                .compaction_epoch_marker_is_committed("handoff-conversation")
                .unwrap()
        );
    }
    reopened
        .save_compaction_projection(successor.clone(), None, Some(&Some(successor.clone())))
        .unwrap();
    reopened.recover_append_receipts().unwrap();
    assert!(reopened.pending_append_receipts().unwrap().is_empty());
    assert_eq!(
        reopened.compaction_epoch("handoff-conversation").unwrap(),
        Some(successor)
    );
    assert_eq!(reopened.inspect("handoff-conversation").unwrap(), rows);
    std::fs::remove_dir_all(store.root()).unwrap();
}

/// A changed authoritative epoch invalidates the terminal witness. A matching
/// source alone is insufficient to overwrite a newer independently published
/// projection; the previous epoch remains intact after the failed append.
#[test]
fn stale_epoch_is_not_overwritten_by_terminal_handoff() {
    let (store, rows) = fixture();
    store.append_many(&rows[..2]).unwrap();
    store
        .install_legacy_compaction_ranges_fixture(
            "handoff-conversation",
            0,
            "new authority",
            Vec::new(),
        )
        .unwrap();
    let previous = store.compaction_epoch("handoff-conversation").unwrap();
    assert!(store.append_many(&rows[2..]).is_err());
    assert_eq!(
        store.compaction_epoch("handoff-conversation").unwrap(),
        previous
    );
}

/// Exact user barriers must never be silently swallowed to make a raw source
/// slice contiguous. Logical admission distinguishes a valid but unsupported
/// interleaved layout from missing or conflicting occurrence evidence.
#[test]
fn admission_rejects_interleaved_source_without_guessing_rows() {
    let (store, mut rows) = fixture();
    let joined = TerminalCompactionHandoff {
        baseline: None,
        replacements: vec![TerminalCompactionReplacement {
            summary_record: None,
            sources: rows[..2].iter().map(|row| row.content.clone()).collect(),
            summary: "joined".into(),
        }],
    }
    .to_content()
    .unwrap();
    rows.insert(1, row(2, "suppressed display or exact barrier".into()));
    for (index, row) in rows.iter_mut().enumerate() {
        row.sequence = index as u64 + 1;
    }
    assert!(!terminal_handoff_source_is_contiguous(&joined, &rows).unwrap());
    rows.remove(2);
    assert!(terminal_handoff_source_is_contiguous(&joined, &rows).is_err());
    assert!(
        !store
            .transcript_path("handoff-conversation")
            .unwrap()
            .exists()
    );
}

/// Incomplete group coverage cannot be certified even when every listed row
/// matches: an unselected ordinal belonging to that group would otherwise be
/// replayed next to a summary of only part of its native execution.
#[test]
fn incomplete_group_keeps_epoch_unpublished() {
    let (store, mut rows) = fixture();
    let extra = TranscriptContextEvent::execution_block_with_metadata(
        mez_agent::ContextSourceKind::ActionResult,
        "result",
        "settled native result",
        mez_agent::ContextExecutionGroupId::new("first").unwrap(),
        2,
        None,
    )
    .unwrap()
    .to_transcript_content();
    rows.insert(1, row(2, extra));
    for (index, row) in rows.iter_mut().enumerate() {
        row.sequence = index as u64 + 1;
    }
    assert!(store.append_many(&rows).is_err());
    assert!(
        store
            .compaction_epoch("handoff-conversation")
            .unwrap()
            .is_none()
    );
}

/// A later legitimate prefix compaction supersedes prior terminal selective
/// summaries. Reconciliation must not mistake that durable successor for a
/// stale handoff and poison all subsequent prompt admission.
#[test]
fn later_prefix_epoch_supersedes_terminal_certificates() {
    let (store, rows) = fixture();
    for entry in &rows {
        store.append(entry).unwrap();
    }
    store
        .save_compaction_epoch("handoff-conversation", 3, "later prefix")
        .unwrap();
    store
        .validate_terminal_compaction_handoffs("handoff-conversation")
        .unwrap();
    assert_eq!(
        store
            .compaction_epoch("handoff-conversation")
            .unwrap()
            .unwrap()
            .summary,
        "later prefix"
    );
}

/// Missing and duplicated exact sources remain integrity conflicts at both
/// prospective admission and committed publication. Diagnostics identify only
/// phase and numeric source positions/counts; private source text and labels
/// must never enter the error. The old epoch and archive remain untouched.
#[test]
fn occurrence_conflicts_report_phase_and_counts_without_source_payloads() {
    let (store, rows) = fixture();
    let handoff = TerminalCompactionHandoff::from_content(&rows[2].content)
        .unwrap()
        .unwrap();
    for (count, source) in [
        (0, vec![rows[1].clone()]),
        (2, vec![rows[0].clone(), rows[0].clone(), rows[1].clone()]),
    ] {
        let admission =
            terminal_handoff_source_is_contiguous(&rows[2].content, &source).unwrap_err();
        let publication = project_terminal_handoff(
            "handoff-conversation",
            10,
            &source,
            handoff.clone(),
            None,
            ProjectionPurpose::SettlementValidation,
        )
        .unwrap_err();
        for (phase, error) in [
            ("preappend", admission),
            ("committed-publication", publication),
        ] {
            assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
            for expected in [
                format!("phase={phase}"),
                "witness_index=0".into(),
                "source_index=0".into(),
                "source_count=1".into(),
                format!("match_count={count}"),
            ] {
                assert!(error.message().contains(&expected), "{}", error.message());
            }
            for private in ["identical text", "same label", "handoff-conversation"] {
                assert!(!error.message().contains(private));
            }
        }
    }
    assert!(
        store
            .compaction_epoch("handoff-conversation")
            .unwrap()
            .is_none()
    );
    assert!(
        !store
            .transcript_path("handoff-conversation")
            .unwrap()
            .exists()
    );
    if store.root().exists() {
        std::fs::remove_dir_all(store.root()).unwrap();
    }
}

/// A sound group split across exact barriers is unsupported, while an ordinal
/// gap is genuine corruption. The unsupported disposition must not disguise
/// the latter or publish a partial selective summary over native evidence.
#[test]
fn split_group_admission_distinguishes_valid_layout_from_corrupt_ordinals() {
    let (store, rows) = fixture();
    for (ordinal, corrupt) in [(2, false), (3, true)] {
        let extra = TranscriptContextEvent::execution_block_with_metadata(
            mez_agent::ContextSourceKind::ActionResult,
            "late result",
            "private result",
            mez_agent::ContextExecutionGroupId::new("first").unwrap(),
            ordinal,
            None,
        )
        .unwrap()
        .to_transcript_content();
        let mut logical = rows[..2].to_vec();
        logical.push(row(3, "exact user barrier".into()));
        logical.push(row(4, extra));
        let result = terminal_handoff_source_is_contiguous(&rows[2].content, &logical);
        if corrupt {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
            assert!(
                error
                    .message()
                    .contains("ordinals are incomplete or reordered")
            );
            assert!(!error.message().contains("private result"));
        } else {
            assert!(!result.unwrap());
        }
    }
    assert!(
        store
            .compaction_epoch("handoff-conversation")
            .unwrap()
            .is_none()
    );
    if store.root().exists() {
        std::fs::remove_dir_all(store.root()).unwrap();
    }
}
