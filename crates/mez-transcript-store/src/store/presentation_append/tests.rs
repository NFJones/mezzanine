use super::*;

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
