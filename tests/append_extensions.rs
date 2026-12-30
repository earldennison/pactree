use pactree::{
    ContextTree, PACT_APPEND_EXTENSIONS_CAPABILITY, PactAppendExtensionBatch,
    PactAppendExtensionOutcome, PactAppendFailure, PactAppendWriter, PactExtensionRecord,
    PactFileReadHandle, PactMemoryOptions,
};
use serde_json::json;

fn record(id: &str, payload: serde_json::Value) -> PactExtensionRecord {
    let mut record = PactExtensionRecord::new("nexus.evidence", "nexus.evidence.v1", id, payload);
    record.index_keys = vec!["session:test".to_string()];
    record
}

fn batch(
    writer: &PactAppendWriter,
    id: &str,
    records: Vec<PactExtensionRecord>,
) -> PactAppendExtensionBatch {
    PactAppendExtensionBatch {
        source: "gateway".to_string(),
        batch_id: id.to_string(),
        expected: writer.version().clone(),
        previous_checkpoint: None,
        checkpoint: None,
        records,
    }
}

#[test]
fn neutral_batches_preserve_context_and_retry_after_reopen() {
    assert_eq!(
        PACT_APPEND_EXTENSIONS_CAPABILITY,
        "pact.append.extensions.v1"
    );
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("neutral.pact");
    let mut writer = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    let before = ContextTree::open_file(&path, None)
        .unwrap()
        .head()
        .unwrap()
        .tree
        .clone();
    let first = batch(
        &writer,
        "b1",
        vec![record("z", json!(null)), record("a", json!(""))],
    );
    let receipt = writer
        .append_extensions(first.clone())
        .unwrap()
        .receipt()
        .unwrap()
        .clone();
    assert_eq!(receipt.row_ids, ["z", "a"]);
    assert_eq!(
        writer.latest_receipt("gateway").unwrap(),
        Some(receipt.clone())
    );
    let mut second = batch(
        &writer,
        "b2",
        vec![record("m", json!({"empty": {}, "raw": "\u{0}\n"}))],
    );
    second.checkpoint = Some(String::new());
    writer.append_extensions(second).unwrap();
    writer.maintain().unwrap();
    writer.close();
    let mut writer = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    assert_eq!(
        writer.append_extensions(first).unwrap(),
        PactAppendExtensionOutcome::AlreadyCommitted(receipt)
    );
    assert_eq!(writer.checkpoint("gateway").unwrap(), Some(String::new()));
    assert_eq!(writer.version().revision, 2);
    let after = ContextTree::open_file(&path, None)
        .unwrap()
        .head()
        .unwrap()
        .tree
        .clone();
    assert_eq!(
        before, after,
        "neutral records must not change context, even at genesis"
    );
    let reader = PactFileReadHandle::open(&path, Some("main")).unwrap();
    let mut cursor = None;
    let mut ids = Vec::new();
    loop {
        let page = reader
            .extensions(
                Some("nexus.evidence"),
                Some("session:test"),
                cursor.as_ref(),
                "after",
                1,
            )
            .unwrap();
        ids.extend(page.rows.iter().map(|row| row.record.record_id.clone()));
        if !page.has_after {
            break;
        }
        cursor = page.after_cursor;
    }
    assert_eq!(ids, ["z", "a", "m"]);
    assert_eq!(reader.extension("z").unwrap().record.payload, json!(null));
}

#[test]
fn neutral_conflicts_are_atomic_and_digest_covers_order_and_payload() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("conflicts.pact");
    let mut writer = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    let first = batch(
        &writer,
        "b1",
        vec![record("z", json!(null)), record("a", json!(""))],
    );
    writer.append_extensions(first.clone()).unwrap();
    let mut changed = first.clone();
    changed.records.reverse();
    assert!(matches!(
        writer.append_extensions(changed),
        Err(PactAppendFailure::IdempotencyConflict)
    ));
    let mut changed = first.clone();
    changed.records[0].payload = json!(false);
    assert!(matches!(
        writer.append_extensions(changed),
        Err(PactAppendFailure::IdempotencyConflict)
    ));
    let mut stale = batch(&writer, "b2", vec![record("other", json!({}))]);
    stale.expected = first.expected;
    assert!(matches!(
        writer.append_extensions(stale),
        Err(PactAppendFailure::Conflict { .. })
    ));
    let mut wrong = batch(&writer, "b2", vec![record("other", json!({}))]);
    wrong.previous_checkpoint = Some(String::new());
    assert!(matches!(
        writer.append_extensions(wrong),
        Err(PactAppendFailure::Conflict { .. })
    ));
    let duplicate = batch(&writer, "b3", vec![record("z", json!(null))]);
    let expected_version = writer.version().clone();
    assert_eq!(
        writer.append_extensions(duplicate).unwrap(),
        PactAppendExtensionOutcome::RecordsAlreadyPresent {
            version: expected_version,
            row_ids: vec!["z".to_string()],
        }
    );
    assert_eq!(writer.lookup("gateway", "b3").unwrap(), None);
    let conflicting = batch(&writer, "b4", vec![record("z", json!(true))]);
    assert!(matches!(
        writer.append_extensions(conflicting),
        Err(PactAppendFailure::IdempotencyConflict)
    ));
    assert_eq!(writer.version().revision, 1);
}

#[test]
fn per_record_idempotency_skips_matching_writes_mixed_and_rejects_conflicts() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("idempotent.pact");
    let mut writer = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    writer.set_automatic_maintenance(false);

    let first = batch(
        &writer,
        "b1",
        vec![
            record("r1", json!({"text": "a"})),
            record("r2", json!({"text": "b"})),
        ],
    );
    writer.append_extensions(first).unwrap();
    assert_eq!(writer.version().revision, 1);
    assert!(writer.lookup_extension("r1").unwrap().is_some());
    assert!(writer.lookup_extension("missing").unwrap().is_none());

    let bytes_after_b1 = std::fs::read(&path).unwrap();

    // Same records in a different batch id and different order: no new revision,
    // identical bytes, no fabricated receipt, and lookup stays None.
    let mut rebatched = batch(
        &writer,
        "b2",
        vec![
            record("r2", json!({"text": "b"})),
            record("r1", json!({"text": "a"})),
        ],
    );
    // Different write-time created_at_ns should not trigger a conflict.
    rebatched.records[0].created_at_ns = Some(999_999_999);
    rebatched.checkpoint = Some("cp-should-not-advance".to_string());
    assert_eq!(
        writer.append_extensions(rebatched).unwrap(),
        PactAppendExtensionOutcome::RecordsAlreadyPresent {
            version: writer.version().clone(),
            row_ids: vec!["r2".to_string(), "r1".to_string()],
        }
    );
    assert_eq!(writer.version().revision, 1);
    assert_eq!(writer.lookup("gateway", "b2").unwrap(), None);
    assert_eq!(writer.checkpoint("gateway").unwrap(), None);
    assert_eq!(std::fs::read(&path).unwrap(), bytes_after_b1);

    // Mixed batch: r2 already exists identically, r3 is new -> writes only r3 in one revision.
    let mixed = batch(
        &writer,
        "b3",
        vec![
            record("r2", json!({"text": "b"})),
            record("r3", json!({"text": "c"})),
        ],
    );
    let mixed_outcome = writer.append_extensions(mixed.clone()).unwrap();
    let mixed_receipt = match mixed_outcome {
        PactAppendExtensionOutcome::Committed(r) => r,
        other => panic!("expected Committed, got {other:?}"),
    };
    assert_eq!(mixed_receipt.row_ids, vec!["r3".to_string()]);
    assert_eq!(writer.version().revision, 2);
    assert!(writer.lookup_extension("r3").unwrap().is_some());

    // Exact retry of mixed batch hits receipt directly.
    assert_eq!(
        writer.append_extensions(mixed.clone()).unwrap(),
        PactAppendExtensionOutcome::AlreadyCommitted(mixed_receipt.clone())
    );
    assert_eq!(writer.version().revision, 2);

    // Same batch_id retry with ONLY created_at_ns changed also returns AlreadyCommitted.
    let mut mixed_restamped = mixed;
    mixed_restamped.records[0].created_at_ns = Some(111_222_333);
    mixed_restamped.records[1].created_at_ns = Some(444_555_666);
    assert_eq!(
        writer.append_extensions(mixed_restamped).unwrap(),
        PactAppendExtensionOutcome::AlreadyCommitted(mixed_receipt)
    );
    assert_eq!(writer.version().revision, 2);

    // Conflicting mixed batch (r2 changed + new r4): rejected atomically, r4 not written.
    let conflict_mixed = batch(
        &writer,
        "b4",
        vec![
            record("r2", json!({"text": "TAMPERED"})),
            record("r4", json!({"text": "d"})),
        ],
    );
    assert!(matches!(
        writer.append_extensions(conflict_mixed),
        Err(PactAppendFailure::IdempotencyConflict)
    ));
    assert_eq!(writer.version().revision, 2);
    assert!(writer.lookup_extension("r4").unwrap().is_none());
    assert_eq!(
        writer.lookup_extension("r2").unwrap().unwrap().payload,
        json!({"text": "b"})
    );

    // Multi-transaction known set (r1 from rev 1 + r3 from rev 2) under unused batch id:
    // no revision, no receipt, checkpoint untouched across reopen, and batch id remains usable.
    let cross_tx = PactAppendExtensionBatch {
        source: "gateway".to_string(),
        batch_id: "b_cross".to_string(),
        expected: writer.version().clone(),
        previous_checkpoint: writer.checkpoint("gateway").unwrap(),
        checkpoint: Some("cp-not-saved".to_string()),
        records: vec![
            record("r1", json!({"text": "a"})),
            record("r3", json!({"text": "c"})),
        ],
    };
    let bytes_before_cross = std::fs::read(&path).unwrap();
    assert_eq!(
        writer.append_extensions(cross_tx).unwrap(),
        PactAppendExtensionOutcome::RecordsAlreadyPresent {
            version: writer.version().clone(),
            row_ids: vec!["r1".to_string(), "r3".to_string()],
        }
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes_before_cross);
    writer.close();

    let mut reopened = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    reopened.set_automatic_maintenance(false);
    assert_eq!(reopened.lookup("gateway", "b_cross").unwrap(), None);
    assert_eq!(reopened.checkpoint("gateway").unwrap(), None);
    let reuse_batch = PactAppendExtensionBatch {
        source: "gateway".to_string(),
        batch_id: "b_cross".to_string(),
        expected: reopened.version().clone(),
        previous_checkpoint: None,
        checkpoint: Some("cp-final".to_string()),
        records: vec![record("r_after_cross", json!({"text": "fresh"}))],
    };
    assert!(matches!(
        reopened.append_extensions(reuse_batch).unwrap(),
        PactAppendExtensionOutcome::Committed(_)
    ));
    assert_eq!(
        reopened.checkpoint("gateway").unwrap().as_deref(),
        Some("cp-final")
    );
}

#[test]
fn per_record_idempotency_stays_index_backed_at_10k_records() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("scale10k.pact");
    let mut writer = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    writer.set_automatic_maintenance(false);

    let batch_size = 500_usize;
    let total_batches = 20_usize; // 10,000 records
    for b in 0..total_batches {
        let mut recs = Vec::with_capacity(batch_size);
        for i in 0..batch_size {
            let id = format!("rec_{b:02}_{i:03}");
            recs.push(record(&id, json!({"seq": b * batch_size + i})));
        }
        let req = batch(&writer, &format!("seed_{b:02}"), recs);
        writer.append_extensions(req).unwrap();
    }
    assert_eq!(writer.version().revision, total_batches as u64);

    let sample_existing = vec![
        record("rec_00_000", json!({"seq": 0})),
        record("rec_09_250", json!({"seq": 9 * batch_size + 250})),
        record("rec_19_499", json!({"seq": 19 * batch_size + 499})),
    ];
    let start = std::time::Instant::now();
    let replay = batch(&writer, "replay_diff_batch", sample_existing);
    let expected_version = writer.version().clone();
    assert_eq!(
        writer.append_extensions(replay).unwrap(),
        PactAppendExtensionOutcome::RecordsAlreadyPresent {
            version: expected_version,
            row_ids: vec![
                "rec_00_000".to_string(),
                "rec_09_250".to_string(),
                "rec_19_499".to_string(),
            ],
        }
    );
    let elapsed = start.elapsed();
    eprintln!("10k-record per-record replay lookup took {elapsed:?}");
    assert_eq!(writer.version().revision, total_batches as u64);
    assert!(
        elapsed.as_secs() < 5,
        "per-record index lookup too slow: {elapsed:?}"
    );
}

#[test]
fn extension_index_avoids_uncompressed_payload_amplification_and_stays_pageable() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("hook-compressed.pact");
    let mut writer = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    writer.set_automatic_maintenance(false);

    let source = "session:bob";
    let mut raw_json_bytes: usize = 0;
    let mut expected_ids = Vec::new();
    let mut prev_cp: Option<String> = None;

    // 10 commits x 50 realistic ~1.6 KiB tool_call hook events (~800 KiB raw JSON) with
    // per-event varied content (matching real hook logs where zstd compresses ~3-5x, not 150x).
    for batch_idx in 0..10_u32 {
        let mut records = Vec::with_capacity(50);
        for item_idx in 0..50_u32 {
            let rec_id = format!("hook_{batch_idx:03}_{item_idx:03}");
            let mut body = String::with_capacity(1400);
            let mut state: u64 =
                (u64::from(batch_idx) << 32) ^ u64::from(item_idx) ^ 0x9e37_79b9_7f4a_7c15;
            for line in 0..24_u32 {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let token = state;
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let hash = state;
                body.push_str(&format!(
                    "src/module_{:02x}/file_{:02x}.rs:{line} span={token:016x} digest={hash:016x}\n",
                    (token & 0xff),
                    ((token >> 8) & 0xff),
                ));
            }
            let payload = json!({
                "version": 1,
                "generation": "ext-idx-gen",
                "binding": {
                    "gateway": "http://127.0.0.1:4100",
                    "agentId": "a_s_bob",
                    "sessionId": "s_bob"
                },
                "event": {
                    "protocol": "nexus.agent-hook/v1",
                    "invocationId": format!("inv-{batch_idx}-{item_idx}"),
                    "binding": { "agentId": "a_s_bob", "runtimeId": "s_bob", "sessionId": "s_bob" },
                    "document": {
                        "kind": "tool_call",
                        "data": {
                            "tool": "run_command",
                            "command": format!("cargo test --package nexus-harness-codex --test app_server_bridge #{batch_idx}:{item_idx}"),
                            "stdout": body
                        }
                    }
                }
            });
            raw_json_bytes += serde_json::to_vec(&payload).unwrap().len();
            let mut rec = PactExtensionRecord::new(
                "nexus.recording.hook.v1",
                "nexus.recording.hook.v1",
                &rec_id,
                payload,
            );
            rec.index_keys = vec![source.to_string()];
            records.push(rec);
            expected_ids.push(rec_id);
        }
        let next_cp = Some(format!("cp-{batch_idx}"));
        let req = PactAppendExtensionBatch {
            source: source.to_string(),
            batch_id: format!("batch-{batch_idx}"),
            expected: writer.version().clone(),
            previous_checkpoint: prev_cp.clone(),
            checkpoint: next_cp.clone(),
            records,
        };
        writer.append_extensions(req).unwrap();
        prev_cp = next_cp;
    }

    let before_repack = writer.maintain().unwrap();
    let after_repack = writer.maintain().unwrap();
    writer.close();

    let file_bytes = std::fs::metadata(&path).unwrap().len() as usize;
    let ratio = file_bytes as f64 / raw_json_bytes as f64;
    eprintln!(
        "extension index metrics: raw_json={raw_json_bytes} B, before_repack={} B (amp={} permille), after_repack={file_bytes} B ({:.3}x raw, amp={} permille)",
        before_repack.file_bytes_before,
        before_repack.derived_amplification_permille,
        ratio,
        after_repack.derived_amplification_permille,
    );
    assert!(
        file_bytes * 100 <= raw_json_bytes * 65,
        "expected compacted .pact <= 65% of raw JSON (got {file_bytes} B / {raw_json_bytes} B = {:.2}x, after_amp={})",
        ratio,
        after_repack.derived_amplification_permille
    );
    assert!(
        after_repack.derived_amplification_permille <= 500,
        "expected post-maintain derived_amplification_permille <= 500, got {}",
        after_repack.derived_amplification_permille
    );

    // Partial reads across ExtensionKey, ExtensionKind, ExtensionOrder, and direct ExtensionRecord.
    let reader = PactFileReadHandle::open(&path, Some("main")).unwrap();
    let mut cursor = None;
    let mut seen_ids = Vec::new();
    loop {
        let page = reader
            .extensions(
                Some("nexus.recording.hook.v1"),
                Some(source),
                cursor.as_ref(),
                "after",
                50,
            )
            .unwrap();
        seen_ids.extend(page.rows.iter().map(|r| r.record.record_id.clone()));
        if !page.has_after {
            break;
        }
        cursor = page.after_cursor;
    }
    assert_eq!(seen_ids, expected_ids);

    // Kind-only and order-only windows also decode identically.
    let kind_page = reader
        .extensions(Some("nexus.recording.hook.v1"), None, None, "before", 5)
        .unwrap();
    assert_eq!(kind_page.rows.len(), 5);
    assert_eq!(kind_page.rows[4].record.record_id, "hook_009_049");

    let order_page = reader.extensions(None, None, None, "before", 2).unwrap();
    assert_eq!(order_page.rows.len(), 2);

    // Direct lookup by record_id works.
    let direct = reader.extension("hook_004_025").unwrap();
    assert_eq!(direct.revision, 5);
    assert_eq!(direct.ordinal, 25);
    assert_eq!(
        direct.record.payload["event"]["invocationId"],
        json!("inv-4-25")
    );
}
