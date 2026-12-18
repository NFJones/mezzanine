use super::*;

/// A valid legacy stream may be larger than the bounded append image. A
/// skippable zstd frame keeps the decoded fixture small and deterministic.
#[test]
fn recorded_history_crosses_observation_bound_and_recovers() {
    let root = crate::tests::temp_root("recorded-history-crossing");
    let cid = "history";
    let store = AgentTranscriptStore::new(&root)
        .with_presentation_compaction_threshold(1)
        .unwrap();
    let rows = [1, 2, 3, 4].map(|seq| crate::tests::presentation(cid, seq));
    store.append_presentation(&rows[0]).unwrap();
    let archive = store.presentation_compressed_path_for(cid).unwrap();
    let mut file = OpenOptions::new().append(true).open(&archive).unwrap();
    file.write_all(&0x184D2A50u32.to_le_bytes()).unwrap();
    file.write_all(&(MAX_BATCH_BYTES as u32).to_le_bytes())
        .unwrap();
    file.set_len(file.metadata().unwrap().len() + MAX_BATCH_BYTES as u64)
        .unwrap();
    file.sync_all().unwrap();
    drop(file);
    let store = store.with_recorded_presentation().unwrap();
    // Legacy archives need not have a qualified frontier. Adoption derives it
    // from the decoded stream rather than trusting a stale last-row value.
    fs::write(root.join(cid).join("presentation-index.tsv"), b"0\n").unwrap();
    assert!(
        store
            .append_recorded_presentation_many_observed(&rows[1..2])
            .is_err()
    );
    store.prepare_recorded_presentation(cid).unwrap();
    let result = store.append_recorded_presentation_many_observed(&rows[1..2]);
    if result.is_err() {
        fs::remove_dir_all(&root).unwrap();
    }
    result.unwrap();
    store
        .tear_next_presentation_batch
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        store
            .append_recorded_presentation_many_observed(&rows[2..])
            .is_err()
    );
    let cold = AgentTranscriptStore::new(&root);
    assert!(cold.recover_pending_presentation_append(cid).unwrap());
    assert_eq!(cold.inspect_presentation(cid).unwrap(), rows);
    assert!(!cold.recover_pending_presentation_append(cid).unwrap());
    // Edits to a previously sealed block need not delay an unrelated warm
    // save. Even damage inside a skippable frame must refuse actual use.
    use std::os::unix::fs::FileExt;
    let file = OpenOptions::new().write(true).open(&archive).unwrap();
    file.write_all_at(&[1], 8192).unwrap();
    let fifth = crate::tests::presentation(cid, 5);
    cold.append_recorded_presentation_many_observed(&[fifth])
        .unwrap();
    assert!(cold.inspect_presentation_for_resize(cid).is_err());
    assert!(cold.archive_session(cid, 100).is_err());
    assert!(!cold.recover_pending_presentation_append(cid).unwrap());
    file.write_all_at(&[0], 8192).unwrap();
    assert_eq!(cold.inspect_presentation(cid).unwrap().len(), 5);
    fs::remove_dir_all(root).unwrap();
}

/// Stop at each durable publication boundary without a subsequent append
/// record. Startup must converge without requiring an unrelated writer.
#[test]
fn sealed_frame_startup_recovers_before_or_after_head_publication() {
    use super::super::{PresentationCompactionWitness, presentation_compaction_digest};
    for phase in 0..=3 {
        let root = crate::tests::temp_root("sealed-frame-startup");
        let store = AgentTranscriptStore::new(&root);
        let cid = "history";
        let rows = [1, 2].map(|n| crate::tests::presentation(cid, n));
        store
            .append_recorded_presentation_many_observed(&rows[..1])
            .unwrap();
        let directory = root.join(cid);
        let tail = store.presentation_path(cid).unwrap();
        let data = fs::read(&tail).unwrap();
        let frame = zstd::stream::encode_all(data.as_slice(), 0).unwrap();
        let witness = PresentationCompactionWitness {
            frame_offset: 0,
            frame_length: frame.len() as u64,
            source_bytes: data.len() as u64,
            source_digest: presentation_compaction_digest(&data),
        };
        store
            .publish_recorded_compaction_witness(cid, &witness)
            .unwrap();
        let archive = store.presentation_compressed_path_for(cid).unwrap();
        if phase > 0 {
            fs::write(
                &archive,
                if phase == 1 {
                    &frame[..frame.len() / 2]
                } else {
                    &frame
                },
            )
            .unwrap();
        }
        if phase == 3 {
            Head::read(&directory, cid)
                .unwrap()
                .unwrap()
                .compacted(&directory, cid, &witness)
                .unwrap();
        }
        let cold = AgentTranscriptStore::new(&root);
        assert!(
            cold.recover_pending_presentation_append_for_startup(cid)
                .unwrap()
                .is_none()
        );
        assert!(
            !store
                .presentation_compaction_witness_path_for(cid)
                .unwrap()
                .exists()
        );
        assert_eq!(cold.inspect_presentation(cid).unwrap(), rows[..1]);
        cold.append_recorded_presentation_many_observed(&rows[1..])
            .unwrap();
        assert_eq!(cold.inspect_presentation(cid).unwrap(), rows);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn sealed_archive_restore_preserves_the_generation_and_frontier() {
    let root = crate::tests::temp_root("sealed-restore");
    let store = AgentTranscriptStore::new(&root)
        .with_presentation_compaction_threshold(1)
        .unwrap();
    let cid = "history";
    let rows = [1, 2, 3].map(|n| crate::tests::presentation(cid, n));
    for row in &rows[..2] {
        store
            .append_recorded_presentation_many_observed(std::slice::from_ref(row))
            .unwrap();
    }
    let head = fs::read(root.join(cid).join("presentation.head")).unwrap();
    assert_eq!(head.len(), 184);
    store.write_presentation_index(cid, 99).unwrap();
    assert!(store.lock_presentation_snapshot(cid).is_err());
    assert!(store.archive_session(cid, 100).is_err());
    store.write_presentation_index(cid, 2).unwrap();
    store.archive_session(cid, 100).unwrap();
    store.restore_archived_session(cid).unwrap();
    assert_eq!(
        fs::read(root.join(cid).join("presentation.head")).unwrap(),
        head
    );
    store
        .append_recorded_presentation_many_observed(&rows[2..])
        .unwrap();
    assert_eq!(store.inspect_presentation(cid).unwrap(), rows);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recorded_publication_sync_failure_and_replaced_root_never_redirect() {
    let root = crate::tests::temp_root("recorded-root-selection");
    let other = crate::tests::temp_root("recorded-other-root");
    let store = AgentTranscriptStore::new(&root)
        .with_recorded_presentation()
        .unwrap();
    let replacement = AgentTranscriptStore::new(&other)
        .with_recorded_presentation()
        .unwrap();
    let cid = "history";
    let rows = [crate::tests::presentation(cid, 1)];
    RECORD_SYNC_FAULT.with(|fault| fault.set(Some(RecordSyncFault::Session)));
    let failure = store.append_presentation_many_observed(&rows).unwrap_err();
    let proof = failure.recovery_evidence().unwrap();
    let path = store.presentation_path(cid).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    fs::rename(root.join(cid), other.join(cid)).unwrap();
    assert!(
        replacement
            .recover_pending_presentation_append(cid)
            .is_err()
    );
    assert!(proof.settle(&replacement, &rows).is_err());
    fs::rename(other.join(cid), root.join(cid)).unwrap();
    assert!(proof.settle(&store, &rows).unwrap());
    assert!(proof.settle(&store, &rows).unwrap());
    assert_eq!(store.inspect_presentation(cid).unwrap(), rows);
    let moved = other.join("original-root");
    fs::rename(&root, &moved).unwrap();
    fs::create_dir(&root).unwrap();
    assert!(store.append_presentation_many_observed(&rows).is_err());
    assert!(!path.exists());
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(other).unwrap();
}

#[test]
fn first_legacy_witness_and_failed_rename_preserve_first_issuance() {
    use super::super::{PresentationCompactionWitness, presentation_compaction_digest};
    let root = crate::tests::temp_root("legacy-before-segment");
    let cid = "history";
    let store = AgentTranscriptStore::new(&root);
    let rows = [1, 2].map(|n| crate::tests::presentation(cid, n));
    store.append_presentation(&rows[0]).unwrap();
    let path = store.presentation_path(cid).unwrap();
    let data = fs::read(&path).unwrap();
    let witness = PresentationCompactionWitness {
        frame_offset: 0,
        frame_length: 100,
        source_bytes: data.len() as u64,
        source_digest: presentation_compaction_digest(&data),
    };
    store
        .write_presentation_compaction_witness(cid, &witness)
        .unwrap();
    let store = store.with_recorded_presentation().unwrap();
    assert!(
        store
            .recover_pending_presentation_append_for_startup(cid)
            .unwrap()
            .is_none()
    );
    assert!(
        !store
            .presentation_compaction_witness_path_for(cid)
            .unwrap()
            .exists()
    );
    RECORD_SYNC_FAULT.with(|fault| fault.set(Some(RecordSyncFault::BeforeRename)));
    let error = store
        .append_presentation_many_observed(&rows[1..])
        .unwrap_err();
    assert_eq!(fs::read(&path).unwrap(), data);
    assert!(!path.with_file_name("presentation-append.pending").exists());
    let evidence = error.recovery_evidence().unwrap();
    assert!(evidence.settle(&store, &rows[1..]).unwrap());
    assert!(evidence.settle(&store, &rows[1..]).unwrap());
    assert_eq!(store.inspect_presentation(cid).unwrap(), rows);
    fs::remove_dir_all(root).unwrap();
}

fn record_bytes() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut batch = Vec::new();
    for sequence in [8, 9] {
        let row = crate::tests::presentation("history", sequence);
        batch.extend(row.encode().unwrap().bytes());
        batch.push(b'\n');
    }
    let mut prefix = crate::tests::presentation("history", 7)
        .encode()
        .unwrap()
        .into_bytes();
    prefix.push(b'\n');
    (encode_record(&prefix, &batch), prefix, batch)
}

fn encode_record(prefix: &[u8], batch: &[u8]) -> Vec<u8> {
    let header = Header {
        version: VERSION,
        conversation_id: "history".into(),
        generation: [1; 16],
        prior_frontier: 7,
        tail_offset: prefix.len() as u64,
        prefix_digest: Sha256::digest(prefix).into(),
        compressed_prefix: None,
        batch_digest: Sha256::digest(batch).into(),
        batch_bytes: batch.len(),
    };
    let mut record = serde_json::to_vec(&header).unwrap();
    record.push(b'\n');
    record.extend(batch);
    record
}

#[test]
fn published_record_survives_reopen_without_replacing_an_existing_owner() {
    let (bytes, prefix, batch) = record_bytes();
    let mut record = AppendRecord::read(bytes.as_slice(), "history", [1; 16]).unwrap();
    let root = crate::tests::temp_root("append-record-publication");
    let store = AgentTranscriptStore::new(root.clone());
    let lease = store
        .acquire_conversation_lock_without_recovery("history")
        .unwrap();
    let directory = store.ensure_session_dir("history").unwrap();
    let tail = store.presentation_path("history").unwrap();
    fs::write(&tail, &prefix).unwrap();
    let file = AgentTranscriptStore::open_presentation_tail_for_append(&tail).unwrap();
    let generation = ensure_tail_generation(&file).unwrap();
    assert_eq!(ensure_tail_generation(&file).unwrap(), generation);
    record.header.generation = generation;
    let mut bytes = serde_json::to_vec(&record.header).unwrap();
    bytes.push(b'\n');
    bytes.extend(&batch);
    let published = PublishedRecord::publish(&root, &directory, &record).unwrap();
    let path = published.path.clone();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert!(PublishedRecord::publish(&root, &directory, &record).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);

    let complete = [prefix, batch].concat();
    fs::write(&tail, &complete).unwrap();
    file.sync_all().unwrap();
    drop(file);
    drop(published);
    drop(lease);
    drop(store);

    let reopened = AgentTranscriptStore::new(root.clone());
    let lease = reopened
        .acquire_conversation_lock_without_recovery("history")
        .unwrap();
    let original_path = directory.join("original-tail");
    fs::rename(&tail, &original_path).unwrap();
    fs::write(&tail, &complete).unwrap();
    let replacement = AgentTranscriptStore::open_presentation_tail_for_append(&tail).unwrap();
    assert!(PublishedRecord::reopen(&directory, "history", &replacement).is_err());
    assert_eq!(tail_generation(&replacement).unwrap(), None);
    assert_ne!(ensure_tail_generation(&replacement).unwrap(), generation);
    assert!(PublishedRecord::reopen(&directory, "history", &replacement).is_err());
    drop(replacement);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(fs::read(&tail).unwrap(), complete);
    fs::rename(&original_path, &tail).unwrap();
    let file =
        AgentTranscriptStore::open_checked_presentation_tail(&tail, OpenOptions::new().read(true))
            .unwrap();
    let (published, record) = PublishedRecord::reopen(&directory, "history", &file).unwrap();
    let length = file.metadata().unwrap().len();
    assert_eq!(
        record.observe_tail(file, length).unwrap(),
        TailImage::Complete
    );
    published.retire().unwrap();
    assert!(!path.exists());
    assert_eq!(fs::read(&tail).unwrap(), complete);
    drop(lease);
    fs::remove_dir_all(root).unwrap();
}

/// The pending record belongs to the original writer, not to a later
/// consumer that happens to see a fully framed prefix at the same path.
#[test]
fn pending_record_preserves_original_history_across_store_operations() {
    use crate::TranscriptStoreErrorKind::Conflict;
    use crate::store::PresentationAppendFailure;

    let (bytes, prefix, _) = record_bytes();
    let mut record = AppendRecord::read(bytes.as_slice(), "history", [1; 16]).unwrap();
    let root = crate::tests::temp_root("pending-presentation-ownership");
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&crate::tests::entry(
            "history",
            1,
            mez_agent::transcript::TranscriptRole::User,
        ))
        .unwrap();
    let row = crate::tests::presentation("history", 7);
    store.append_presentation(&row).unwrap();
    let tail = store.presentation_path("history").unwrap();
    let directory = tail.parent().unwrap();
    let index = directory.join("presentation-index.tsv");
    let original_index = fs::read(&index).unwrap();
    let lease = store
        .acquire_conversation_lock_without_recovery("history")
        .unwrap();
    let file = AgentTranscriptStore::open_presentation_tail_for_append(&tail).unwrap();
    record.header.generation = ensure_tail_generation(&file).unwrap();
    let published = PublishedRecord::publish(&root, directory, &record).unwrap();
    let pending_path = published.path.clone();
    let pending_bytes = fs::read(&pending_path).unwrap();
    drop(published);
    drop(file);
    drop(lease);
    drop(store);

    let reopened = AgentTranscriptStore::new(root.clone());
    let next = crate::tests::presentation("history", 8);
    let is_conflict = |error: TranscriptStoreError| error.kind() == Conflict;
    assert!(reopened.append_presentation(&next).is_err_and(is_conflict));
    assert!(matches!(
        reopened.append_presentation_many_observed(&[next]),
        Err(PresentationAppendFailure::NotIssued(error)) if error.kind() == Conflict
    ));
    assert!(
        reopened
            .lock_presentation_snapshot("history")
            .is_err_and(is_conflict)
    );
    assert!(
        reopened
            .inspect_presentation_for_resize("history")
            .is_err_and(is_conflict)
    );
    assert!(
        reopened
            .latest_presentation_sequence("history")
            .is_err_and(is_conflict)
    );
    assert!(
        reopened
            .fork("history", "forked", 100)
            .is_err_and(is_conflict)
    );
    assert!(
        reopened
            .archive_session("history", 100)
            .is_err_and(is_conflict)
    );
    assert!(reopened.delete("history").is_err_and(is_conflict));
    assert_eq!(fs::read(&pending_path).unwrap(), pending_bytes);
    assert_eq!(fs::read(&tail).unwrap(), prefix);
    assert_eq!(fs::read(index).unwrap(), original_index);
    assert!(!root.join("forked").exists());
    reopened
        .append_presentation(&crate::tests::presentation("sibling", 1))
        .unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Each exact on-disk state converges to the same three rows. If metadata
/// publication fails after the payload sync, the next recovery adds no bytes.
#[test]
fn pending_record_recovers_exact_suffix_once() {
    let (bytes, prefix, batch) = record_bytes();
    let framed = batch.iter().position(|byte| *byte == b'\n').unwrap() + 1;
    let complete = [&prefix[..], &batch[..]].concat();
    for written in [0, framed, framed + 1, batch.len()] {
        let root = crate::tests::temp_root("presentation-append-recovery");
        let store = AgentTranscriptStore::new(root.clone());
        let first = crate::tests::presentation("history", 7);
        store.append_presentation(&first).unwrap();
        let tail = store.presentation_path("history").unwrap();
        let directory = tail.parent().unwrap();
        let lease = store
            .acquire_conversation_lock_without_recovery("history")
            .unwrap();
        let mut file = AgentTranscriptStore::open_presentation_tail_for_append(&tail).unwrap();
        let mut record = AppendRecord::read(bytes.as_slice(), "history", [1; 16]).unwrap();
        record.header.generation = ensure_tail_generation(&file).unwrap();
        let published = PublishedRecord::publish(&root, directory, &record).unwrap();
        let pending = published.path.clone();
        let original_record = fs::read(&pending).unwrap();
        file.write_all(&batch[..written]).unwrap();
        file.sync_all().unwrap();
        drop((published, file, lease, store));

        let reopened = AgentTranscriptStore::new(root.clone());
        if written == framed {
            let obstruction = directory.join("presentation-index.tsv.pending");
            fs::create_dir(&obstruction).unwrap();
            assert!(
                reopened
                    .recover_pending_presentation_append("history")
                    .is_err()
            );
            assert_eq!(fs::read(&tail).unwrap(), complete);
            assert_eq!(fs::read(&pending).unwrap(), original_record);
            fs::remove_dir(obstruction).unwrap();
        }
        assert!(
            reopened
                .recover_pending_presentation_append("history")
                .unwrap()
        );
        assert!(
            !reopened
                .recover_pending_presentation_append("history")
                .unwrap()
        );
        assert!(!pending.exists());
        assert_eq!(fs::read(&tail).unwrap(), complete);
        let (lease, rows, frontier) = reopened.lock_presentation_snapshot("history").unwrap();
        assert_eq!(frontier, 9);
        assert_eq!(
            rows,
            [
                first,
                crate::tests::presentation("history", 8),
                crate::tests::presentation("history", 9)
            ]
        );
        drop(lease);
        fs::remove_dir_all(root).unwrap();
    }
}

/// The recorded writer uses its original batch as recovery source after a
/// torn write, and cannot compact that source out from under its record.
#[test]
fn recorded_writer_recovers_torn_batch_without_compacting_its_source() {
    use super::super::PresentationAppendFailure;

    let root = crate::tests::temp_root("recorded-writer-torn-batch");
    let cid = "history";
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1)
        .unwrap();
    let rows = [
        crate::tests::presentation(cid, 1),
        crate::tests::presentation(cid, 2),
    ];
    store.tear_next_presentation_batch_for_tests();
    let error = store
        .append_recorded_presentation_many_observed(&rows)
        .unwrap_err();
    assert!(matches!(error, PresentationAppendFailure::Uncertain {
        assigned: Some(ref assigned), pending_index: None, ..
    } if assigned == &(1..=2)));
    let tail = store.presentation_path(cid).unwrap();
    let pending = tail.with_file_name("presentation-append.pending");
    let compressed = store.presentation_compressed_path_for(cid).unwrap();
    let torn = fs::read(&tail).unwrap();
    let mut expected_torn = rows[0].encode().unwrap().into_bytes();
    expected_torn.push(b'\n');
    expected_torn.push(rows[1].encode().unwrap().as_bytes()[0]);
    assert_eq!(torn, expected_torn);
    assert!(pending.is_file());
    assert!(!compressed.exists());
    drop(store);

    let reopened = AgentTranscriptStore::new(root.clone());
    assert!(reopened.recover_pending_presentation_append(cid).unwrap());
    assert!(!reopened.recover_pending_presentation_append(cid).unwrap());
    assert_eq!(reopened.inspect_presentation(cid).unwrap(), rows);
    assert_eq!(reopened.latest_presentation_sequence(cid).unwrap(), 2);
    assert!(!compressed.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recorded_writer_reclaims_previous_tail_before_publishing_next_record() {
    let root = crate::tests::temp_root("recorded-writer-reclaims-tail");
    let cid = "history";
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1)
        .unwrap();
    let rows = [1, 2, 3].map(|sequence| crate::tests::presentation(cid, sequence));
    let tail = store.presentation_path(cid).unwrap();
    let archive = store.presentation_compressed_path_for(cid).unwrap();
    let pending = tail.with_file_name("presentation-append.pending");
    for (offset, row) in rows.iter().enumerate() {
        let bytes = store
            .append_recorded_presentation_many_observed(std::slice::from_ref(row))
            .unwrap();
        assert_eq!(bytes, row.encode().unwrap().len() + 1);
        assert!(!pending.exists());
        assert_eq!(archive.exists(), offset != 0);
        assert_eq!(
            fs::read_to_string(&tail).unwrap(),
            format!("{}\n", row.encode().unwrap())
        );
        assert_eq!(store.inspect_presentation(cid).unwrap(), rows[..=offset]);
    }
    drop(store);
    let reopened = AgentTranscriptStore::new(root.clone());
    assert_eq!(reopened.inspect_presentation(cid).unwrap(), rows);
    assert_eq!(reopened.latest_presentation_sequence(cid).unwrap(), 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recorded_writer_keeps_the_next_tail_observable() {
    let root = crate::tests::temp_root("recorded-writer-prospective-tail");
    let cid = "history";
    let rows = [1, 2, 3, 4].map(|sequence| crate::tests::presentation(cid, sequence));
    let row_bytes = |row: &AgentPresentationEntry| row.encode().unwrap().len() as u64 + 1;
    let bound = row_bytes(&rows[0]) + row_bytes(&rows[1]);
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(bound + 1)
        .unwrap();
    let tail = store.presentation_path(cid).unwrap();
    let archive = store.presentation_compressed_path_for(cid).unwrap();
    let append = |batch| store.append_recorded_presentation_many_with_tail_bound(batch, bound);

    append(&rows[..2]).unwrap();
    assert_eq!(fs::metadata(&tail).unwrap().len(), bound);
    assert!(!archive.exists());
    append(&rows[2..3]).unwrap();
    // Before the fix the previous call succeeds but strands this one.
    append(&rows[3..]).unwrap();
    assert!(archive.exists());
    assert!(fs::metadata(&tail).unwrap().len() <= bound);
    assert_eq!(store.inspect_presentation(cid).unwrap(), rows);
    assert_eq!(store.latest_presentation_sequence(cid).unwrap(), 4);
    assert!(!tail.with_file_name("presentation-append.pending").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recorded_reclamation_interruption_does_not_issue_next_batch() {
    use crate::store::{BEFORE_PRESENTATION_TAIL_RETIREMENT, PresentationAppendFailure};

    let root = crate::tests::temp_root("recorded-reclamation-interruption");
    let cid = "history";
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1)
        .unwrap();
    let [first, next] = [1, 2].map(|sequence| crate::tests::presentation(cid, sequence));
    let tail = store.presentation_path(cid).unwrap();
    let index = tail.with_file_name("presentation-index.tsv");
    let pending = tail.with_file_name("presentation-append.pending");
    let witness = store.presentation_compaction_witness_path_for(cid).unwrap();
    let archive = store.presentation_compressed_path_for(cid).unwrap();
    store
        .append_recorded_presentation_many_observed(std::slice::from_ref(&first))
        .unwrap();
    let first_bytes = fs::read(&tail).unwrap();
    let first_index = fs::read(&index).unwrap();
    let moved_tail = root.join("original-tail");
    let moved = moved_tail.clone();
    BEFORE_PRESENTATION_TAIL_RETIREMENT.with(|probe| {
        assert!(
            probe
                .replace(Some(Box::new(move |path| {
                    fs::rename(path, moved).unwrap();
                    fs::write(path, b"replacement\n").unwrap();
                })))
                .is_none()
        );
    });
    let failure = store
        .append_recorded_presentation_many_observed(std::slice::from_ref(&next))
        .unwrap_err();
    assert!(
        matches!(failure, PresentationAppendFailure::NotIssued(error)
        if error.kind() == TranscriptStoreErrorKind::Conflict)
    );
    assert_eq!(fs::read(&tail).unwrap(), b"replacement\n");
    assert!(fs::read(&moved_tail).unwrap().is_empty());
    assert_eq!(fs::read(&index).unwrap(), first_index);
    assert!(!pending.exists());
    assert!(witness.is_file());
    assert_eq!(
        zstd::stream::decode_all(File::open(&archive).unwrap()).unwrap(),
        first_bytes
    );
    fs::rename(moved_tail, &tail).unwrap();
    drop(store);

    let reopened = AgentTranscriptStore::new(root.clone());
    assert_eq!(
        reopened.inspect_presentation(cid).unwrap().as_slice(),
        std::slice::from_ref(&first)
    );
    let failure = reopened
        .append_recorded_presentation_many_observed(std::slice::from_ref(&next))
        .unwrap_err();
    assert!(
        matches!(failure, PresentationAppendFailure::NotIssued(error)
        if error.kind() == TranscriptStoreErrorKind::Conflict)
    );
    assert!(witness.is_file());
    assert!(!pending.exists());
    // Only the existing compaction owner may finish its interrupted work.
    reopened.append_presentation(&next).unwrap();
    assert_eq!(reopened.inspect_presentation(cid).unwrap(), [first, next]);
    assert!(!witness.exists());
    fs::remove_dir_all(root).unwrap();
}

/// Live recovery needs both original file identities and the exact ordered
/// batch, even if a replacement backing file has identical contents.
#[test]
fn live_recorded_settlement_requires_original_record_tail_and_rows() {
    let root = crate::tests::temp_root("live-recorded-settlement");
    let cid = "history";
    let store = AgentTranscriptStore::new(root.clone());
    let rows = [
        crate::tests::presentation(cid, 1),
        crate::tests::presentation(cid, 2),
    ];
    store.tear_next_presentation_batch_for_tests();
    let failure = store
        .append_recorded_presentation_many_observed(&rows)
        .unwrap_err();
    let token = failure.pending_recorded_append().unwrap().clone();
    assert!(failure.pending_index_publication().is_none());
    let tail = store.presentation_path(cid).unwrap();
    let pending = tail.with_file_name("presentation-append.pending");
    let index = tail.with_file_name("presentation-index.tsv");
    let torn = fs::read(&tail).unwrap();
    let image = fs::read(&pending).unwrap();
    let assert_refused = |entries: &[AgentPresentationEntry]| {
        let error = store
            .settle_recorded_presentation(&token, entries)
            .unwrap_err();
        assert_eq!(error.kind(), TranscriptStoreErrorKind::Conflict);
        assert_eq!(fs::read(&tail).unwrap(), torn);
        assert_eq!(fs::read(&pending).unwrap(), image);
        assert!(!index.exists());
    };
    assert_refused(&rows[..1]);
    assert_refused(&[rows[1].clone(), rows[0].clone()]);

    let moved_record = pending.with_file_name("original-record");
    fs::rename(&pending, &moved_record).unwrap();
    fs::write(&pending, &image).unwrap();
    assert_refused(&rows);
    fs::rename(moved_record, &pending).unwrap();

    let moved_tail = tail.with_file_name("original-tail");
    fs::rename(&tail, &moved_tail).unwrap();
    fs::write(&tail, &torn).unwrap();
    let replacement = File::open(&tail).unwrap();
    let generation = tail_generation(&File::open(&moved_tail).unwrap())
        .unwrap()
        .unwrap();
    rustix::fs::fsetxattr(
        &replacement,
        TAIL_GENERATION,
        &generation,
        rustix::fs::XattrFlags::CREATE,
    )
    .unwrap();
    assert_refused(&rows);
    fs::rename(moved_tail, &tail).unwrap();

    assert!(store.settle_recorded_presentation(&token, &rows).unwrap());
    let settled = fs::read(&tail).unwrap();
    assert!(!store.settle_recorded_presentation(&token, &rows).unwrap());
    assert_eq!(fs::read(&tail).unwrap(), settled);
    assert_eq!(store.inspect_presentation(cid).unwrap(), rows);
    assert_eq!(store.latest_presentation_sequence(cid).unwrap(), 2);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recorded_writer_refuses_oversized_cleartext_prefix_before_publication() {
    use super::super::PresentationAppendFailure;

    let root = crate::tests::temp_root("recorded-writer-prefix-bound");
    let cid = "history";
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(8 * 1024 * 1024)
        .unwrap();
    let mut first = crate::tests::presentation(cid, 1);
    first.source_text = Some("x".repeat(MAX_ENCODED_ROW_BYTES));
    first.source_content_type = Some("text/plain; charset=utf-8".into());
    store.append_presentation(&first).unwrap();
    let tail = store.presentation_path(cid).unwrap();
    let index = tail.with_file_name("presentation-index.tsv");
    let before = fs::read(&tail).unwrap();
    let old_index = fs::read(&index).unwrap();
    let next = crate::tests::presentation(cid, 2);
    let failure = store
        .append_recorded_presentation_many_observed(&[next])
        .unwrap_err();
    assert!(
        matches!(failure, PresentationAppendFailure::NotIssued(ref error)
        if error.message().contains("prefix row is unterminated or exceeds"))
    );
    assert_eq!(fs::read(&tail).unwrap(), before);
    assert_eq!(fs::read(index).unwrap(), old_index);
    assert!(!tail.with_file_name("presentation-append.pending").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recorded_writer_rejects_unqualified_index_without_decoding_compressed_history() {
    use super::super::PresentationAppendFailure;

    let root = crate::tests::temp_root("recorded-writer-index-bound");
    let cid = "history";
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1)
        .unwrap();
    store
        .append_presentation(&crate::tests::presentation(cid, 1))
        .unwrap();
    let tail = store.presentation_path(cid).unwrap();
    let archive = store.presentation_compressed_path_for(cid).unwrap();
    let index = tail.with_file_name("presentation-index.tsv");
    // An attempt to decode the archive would return a different diagnostic.
    fs::write(&archive, b"not a zstd stream").unwrap();
    for unqualified in [b"".as_slice(), b"1\n", &[b' '; 129]] {
        fs::write(&index, unqualified).unwrap();
        let next = crate::tests::presentation(cid, 2);
        let failure = store
            .append_recorded_presentation_many_observed(&[next])
            .unwrap_err();
        let expected = if unqualified.len() > 128 {
            "index exceeds the observation bound"
        } else {
            "requires a qualified index"
        };
        assert!(
            matches!(failure, PresentationAppendFailure::NotIssued(ref error)
            if error.message().contains(expected))
        );
        assert_eq!(fs::read(&index).unwrap(), unqualified);
        assert!(fs::read(&tail).unwrap().is_empty());
        assert!(!tail.with_file_name("presentation-append.pending").exists());
        assert_eq!(fs::read(&archive).unwrap(), b"not a zstd stream");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recorded_row_preparation_charges_repeated_styles_before_encoding() {
    let mut row = crate::tests::presentation("history", 1);
    row.terminal_width = 1;
    row.display_lines = vec!["abcd".into()];
    row.style_names = vec!["abcdefghij".into()];
    row.copy_lines.clear();
    row.ansi_text = None;
    let normalized = row.normalized_for_agent_log_wrap();
    assert_eq!(normalized.style_names.len(), 4);
    let error = row.normalize_recorded_append(64).unwrap_err();
    assert!(error.message().contains("row preparation bound"));
    assert_eq!(row.normalize_recorded_append(128).unwrap(), normalized);
}

/// A visible rename is not enough to issue rows. Recovery must pass the
/// same publication barriers before acting on that original record.
#[test]
fn pending_record_publication_sync_failure_blocks_tail_mutation() {
    for point in [RecordSyncFault::Session, RecordSyncFault::Root] {
        let root = crate::tests::temp_root("presentation-publication-sync");
        let store = AgentTranscriptStore::new(root.clone());
        let row = crate::tests::presentation("history", 7);
        let next = crate::tests::presentation("history", 8);
        store.append_presentation(&row).unwrap();
        let tail = store.presentation_path("history").unwrap();
        let pending = tail.with_file_name("presentation-append.pending");
        let index = tail.with_file_name("presentation-index.tsv");
        let prefix = fs::read(&tail).unwrap();
        let old_index = fs::read(&index).unwrap();
        RECORD_SYNC_FAULT.with(|fault| fault.set(Some(point)));
        let failure = store
            .append_recorded_presentation_many_observed(std::slice::from_ref(&next))
            .unwrap_err();
        assert!(matches!(
            failure,
            super::super::PresentationAppendFailure::NotIssued(_)
        ));
        let error = failure.into_error();
        assert_eq!(error.io_kind(), Some(std::io::ErrorKind::Other));
        assert_eq!(fs::read(&tail).unwrap(), prefix);
        let record = fs::read(&pending).unwrap();
        drop(store);

        let reopened = AgentTranscriptStore::new(root.clone());
        RECORD_SYNC_FAULT.with(|fault| fault.set(Some(point)));
        let error = reopened
            .recover_pending_presentation_append("history")
            .unwrap_err();
        assert_eq!(error.io_kind(), Some(std::io::ErrorKind::Other));
        assert_eq!(fs::read(&pending).unwrap(), record);
        assert_eq!(fs::read(&tail).unwrap(), prefix);
        assert_eq!(fs::read(&index).unwrap(), old_index);
        assert!(
            reopened
                .recover_pending_presentation_append("history")
                .unwrap()
        );
        assert!(!pending.exists());
        assert_eq!(
            reopened.inspect_presentation("history").unwrap(),
            [row, next]
        );
        fs::remove_dir_all(root).unwrap();
    }
}

/// An unlink without directory sync leaves retirement uncertain even when
/// the tail and index are already complete and the record name is absent.
#[test]
fn pending_record_retirement_sync_failure_is_not_success() {
    let root = crate::tests::temp_root("presentation-retirement-sync");
    let store = AgentTranscriptStore::new(root.clone());
    let row = crate::tests::presentation("history", 7);
    let next = crate::tests::presentation("history", 8);
    store.append_presentation(&row).unwrap();
    store
        .stage_torn_presentation_append_for_tests(&next)
        .unwrap();
    let tail = store.presentation_path("history").unwrap();
    let pending = tail.with_file_name("presentation-append.pending");
    RECORD_SYNC_FAULT.with(|fault| fault.set(Some(RecordSyncFault::Retirement)));
    let error = store
        .recover_pending_presentation_append("history")
        .unwrap_err();
    assert_eq!(error.io_kind(), Some(std::io::ErrorKind::Other));
    assert!(!pending.exists());
    let complete = fs::read(&tail).unwrap();
    drop(store);

    let reopened = AgentTranscriptStore::new(root.clone());
    assert!(
        !reopened
            .recover_pending_presentation_append("history")
            .unwrap()
    );
    assert_eq!(
        reopened.inspect_presentation("history").unwrap(),
        [row, next]
    );
    assert_eq!(reopened.latest_presentation_sequence("history").unwrap(), 8);
    assert_eq!(fs::read(tail).unwrap(), complete);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn startup_refusal_keeps_exact_pending_append_untouched() {
    let root = crate::tests::temp_root("presentation-startup-veto");
    let store = AgentTranscriptStore::new(root.clone());
    let row = crate::tests::presentation("history", 7);
    store.append_presentation(&row).unwrap();
    store
        .stage_torn_presentation_append_for_tests(&row)
        .unwrap();
    let tail = store.presentation_path("history").unwrap();
    let paths = [
        tail.with_file_name("presentation-append.pending"),
        tail.with_file_name("presentation-index.tsv"),
        tail,
    ];
    let before = paths.each_ref().map(|path| fs::read(path).unwrap());
    store.retain_startup_refusal("history").unwrap();
    let reopened = AgentTranscriptStore::new(root.clone());
    let refusal = reopened
        .recover_pending_presentation_append_for_startup("history")
        .unwrap()
        .unwrap();
    assert_eq!(refusal.kind(), TranscriptStoreErrorKind::Conflict);
    assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
    fs::remove_dir_all(root).unwrap();
}

/// A settled compacted prefix can coexist with a pending append only when
/// its exact bytes match the record and no compaction is in progress.
#[test]
fn recovery_requires_exact_settled_compressed_prefix() {
    let root = crate::tests::temp_root("presentation-recovery-compressed-prefix");
    let cid = "history";
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1)
        .unwrap();
    let first = crate::tests::presentation(cid, 7);
    let next = crate::tests::presentation(cid, 8);
    store.append_presentation(&first).unwrap();
    let tail = store.presentation_path(cid).unwrap();
    let compressed = store.presentation_compressed_path_for(cid).unwrap();
    let witness = store.presentation_compaction_witness_path_for(cid).unwrap();
    assert!(fs::read(&tail).unwrap().is_empty());
    assert!(!witness.exists());
    let archive = fs::read(&compressed).unwrap();
    assert!(!archive.is_empty());
    let store = store.with_presentation_compaction_threshold(8192).unwrap();
    store.append_presentation(&next).unwrap();
    assert!(!fs::read(&tail).unwrap().is_empty());
    let pending_row = crate::tests::presentation(cid, 9);
    store
        .stage_torn_presentation_append_for_tests(&pending_row)
        .unwrap();
    let paths = [
        tail.with_file_name("presentation-append.pending"),
        tail.with_file_name("presentation-index.tsv"),
        tail,
    ];
    let before = paths.each_ref().map(|path| fs::read(path).unwrap());
    drop(store);

    let reopened = AgentTranscriptStore::new(root.clone());
    reopened.write_presentation_index(cid, 6).unwrap();
    let regressed_index = fs::read(&paths[1]).unwrap();
    assert_eq!(
        reopened
            .recover_pending_presentation_append(cid)
            .unwrap_err()
            .kind(),
        TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(fs::read(&paths[0]).unwrap(), before[0]);
    assert_eq!(fs::read(&paths[1]).unwrap(), regressed_index);
    assert_eq!(fs::read(&paths[2]).unwrap(), before[2]);
    assert_eq!(fs::read(&compressed).unwrap(), archive);
    fs::write(&paths[1], &before[1]).unwrap();
    let assert_refused = || {
        let error = reopened
            .recover_pending_presentation_append(cid)
            .unwrap_err();
        assert_eq!(error.kind(), TranscriptStoreErrorKind::Conflict);
        assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
    };
    let mut changed = archive.clone();
    changed[0] ^= 1;
    fs::write(&compressed, &changed).unwrap();
    assert_refused();
    assert_eq!(fs::read(&compressed).unwrap(), changed);
    fs::write(&compressed, &archive).unwrap();
    fs::write(&witness, b"unsettled compaction").unwrap();
    assert_refused();
    assert_eq!(fs::read(&witness).unwrap(), b"unsettled compaction");
    fs::remove_file(witness).unwrap();

    assert!(reopened.recover_pending_presentation_append(cid).unwrap());
    assert!(!reopened.recover_pending_presentation_append(cid).unwrap());
    assert_eq!(
        reopened.inspect_presentation(cid).unwrap(),
        [first, next, pending_row]
    );
    assert_eq!(reopened.latest_presentation_sequence(cid).unwrap(), 9);
    assert_eq!(fs::read(compressed).unwrap(), archive);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recovery_refuses_oversized_prefix_before_mutation() {
    let (_, _, batch) = record_bytes();
    let root = crate::tests::temp_root("presentation-recovery-prefix-limit");
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(8 * 1024 * 1024)
        .unwrap();
    let mut row = crate::tests::presentation("history", 7);
    row.source_text = Some("x".repeat(MAX_ENCODED_ROW_BYTES));
    row.source_content_type = Some("text/plain; charset=utf-8".into());
    store.append_presentation(&row).unwrap();
    let tail = store.presentation_path("history").unwrap();
    let directory = tail.parent().unwrap();
    let index = directory.join("presentation-index.tsv");
    let original_index = fs::read(&index).unwrap();
    let prefix = fs::read(&tail).unwrap();
    assert!(prefix.len() > MAX_ENCODED_ROW_BYTES + 1);
    let lease = store
        .acquire_conversation_lock_without_recovery("history")
        .unwrap();
    let file = AgentTranscriptStore::open_presentation_tail_for_append(&tail).unwrap();
    let bytes = encode_record(&prefix, &batch);
    let mut record = AppendRecord::read(bytes.as_slice(), "history", [1; 16]).unwrap();
    record.header.generation = ensure_tail_generation(&file).unwrap();
    let published = PublishedRecord::publish(&root, directory, &record).unwrap();
    let pending = published.path.clone();
    let original_record = fs::read(&pending).unwrap();
    drop((published, file, lease, store));

    let reopened = AgentTranscriptStore::new(root.clone());
    let error = reopened
        .recover_pending_presentation_append("history")
        .unwrap_err();
    assert!(
        error.message().contains("exceeds encoded size bound"),
        "{error}"
    );
    assert_eq!(fs::read(&tail).unwrap(), prefix);
    assert_eq!(fs::read(&index).unwrap(), original_index);
    assert_eq!(fs::read(&pending).unwrap(), original_record);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn exact_prefix_distinguishes_absent_partial_complete_and_divergent() {
    let (bytes, prefix, batch) = record_bytes();
    let record = AppendRecord::read(bytes.as_slice(), "history", [1; 16]).unwrap();
    let first_row_end = batch.iter().position(|byte| *byte == b'\n').unwrap() + 1;
    for (written, expected) in [
        (0, TailImage::Absent),
        (
            first_row_end,
            TailImage::Partial {
                bytes: first_row_end,
            },
        ),
        (
            first_row_end + 1,
            TailImage::Partial {
                bytes: first_row_end + 1,
            },
        ),
        (batch.len(), TailImage::Complete),
    ] {
        let mut tail = prefix.clone();
        tail.extend(&batch[..written]);
        assert_eq!(
            record
                .observe_tail(tail.as_slice(), tail.len() as u64)
                .unwrap(),
            expected
        );
    }

    let mut tail = prefix.clone();
    tail.extend(&batch);
    let mut changed_prefix = tail.clone();
    changed_prefix[0] ^= 1;
    let mut changed_batch = tail.clone();
    changed_batch[prefix.len()] ^= 1;
    let mut later_write = tail;
    later_write.push(b'\n');
    for divergent in [
        &prefix[..prefix.len() - 1],
        &changed_prefix,
        &changed_batch,
        &later_write,
    ] {
        assert_eq!(
            record
                .observe_tail(divergent, divergent.len() as u64)
                .unwrap(),
            TailImage::Divergent
        );
    }
}

#[test]
fn record_refuses_other_destination_generation_and_changed_payload() {
    let (bytes, _, _) = record_bytes();
    assert!(AppendRecord::read(bytes.as_slice(), "other", [1; 16]).is_err());
    assert!(AppendRecord::read(bytes.as_slice(), "history", [2; 16]).is_err());
    assert!(AppendRecord::read(&bytes[..bytes.len() - 1], "history", [1; 16]).is_err());
    let mut trailing = bytes.clone();
    trailing.push(b'\n');
    assert!(AppendRecord::read(trailing.as_slice(), "history", [1; 16]).is_err());
    let mut changed = bytes;
    let last = changed.len() - 2;
    changed[last] ^= 1;
    assert!(AppendRecord::read(changed.as_slice(), "history", [1; 16]).is_err());
}

#[test]
fn record_bounds_the_row_before_decoding_and_does_not_wrap_it() {
    let (_, prefix, batch) = record_bytes();
    let first_row_end = batch.iter().position(|byte| *byte == b'\n').unwrap();
    let row = std::str::from_utf8(&batch[..first_row_end]).unwrap();

    let check_error = |line: &str, message: &str| {
        let bytes = encode_record(&prefix, format!("{line}\n").as_bytes());
        let Err(error) = AppendRecord::read(bytes.as_slice(), "history", [1; 16]) else {
            panic!("invalid row qualified");
        };
        assert!(error.message().contains(message), "{error}");
    };
    check_error(&"x".repeat(MAX_ENCODED_ROW_BYTES + 1), "encoded size bound");
    check_error(&format!("{row}\textra"), "row layout");

    let wide = row.replace("mez> hello", &"x".repeat(200));
    assert_ne!(row, wide);
    assert!(AgentPresentationEntry::decode(&wide).is_ok());
    check_error(&wide, "line exceeds");
}

#[test]
fn record_refuses_digest_valid_foreign_reordered_and_special_rows() {
    let (_, prefix, _) = record_bytes();
    let first = crate::tests::presentation("history", 8);
    let second = crate::tests::presentation("history", 9);
    let foreign = crate::tests::presentation("other", 8);
    let mut special = first.clone();
    special.source_text = Some("peer row".into());
    special.source_content_type = Some(crate::PEER_PRESENTATION_CONTENT_TYPE.into());

    for [a, b] in [[&foreign, &second], [&second, &first], [&special, &second]] {
        let batch = format!("{}\n{}\n", a.encode().unwrap(), b.encode().unwrap());
        let bytes = encode_record(&prefix, batch.as_bytes());
        let Err(error) = AppendRecord::read(bytes.as_slice(), "history", [1; 16]) else {
            panic!("foreign, reordered, or special row qualified");
        };
        assert!(
            error.message().contains("foreign or unordered rows"),
            "{error}"
        );
    }
}
