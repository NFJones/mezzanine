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
