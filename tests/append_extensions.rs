use pactree::{
    ContextTree, PACT_APPEND_EXTENSIONS_CAPABILITY, PactAppendExtensionBatch, PactAppendFailure,
    PactAppendOutcome, PactAppendWriter, PactExtensionRecord, PactFileReadHandle,
    PactMemoryOptions,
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
        PactAppendOutcome::AlreadyCommitted(receipt)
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
    assert!(matches!(
        writer.append_extensions(duplicate),
        Err(PactAppendFailure::IdempotencyConflict)
    ));
    assert_eq!(writer.version().revision, 1);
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
