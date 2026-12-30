use serde_json::json;

use crate::trace::BoundaryKind;
use crate::{Component, ContextTree, PactExtensionRecord, PactExtensionWriter, PactFileReadHandle};

fn record(id: &str, path: &str) -> PactExtensionRecord {
    PactExtensionRecord::new(
        "pactree.fs.change",
        "pactree.fs.change.v1",
        id,
        json!({"path": path, "kind": "modified"}),
    )
}

#[test]
fn extension_only_commits_are_durable_and_bounded() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("extensions.pact");
    let mut tree = ContextTree::with_id("extension_test").expect("tree");
    tree.save_file(&path).expect("save baseline");

    tree.stage_extensions(vec![record("change-1", "/one.txt")])
        .expect("stage extension");
    assert!(tree.has_staged());
    let commit = tree
        .seal_staged(BoundaryKind::Adhoc)
        .expect("seal extension")
        .expect("commit");

    let handle = PactFileReadHandle::open(&path, None).expect("open read handle");
    let page = handle
        .extensions(Some("pactree.fs.change"), None, None, "before", 10)
        .expect("read extensions");
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].revision, commit.revision);
    assert_eq!(page.rows[0].record.record_id, "change-1");
    assert_eq!(page.rows[0].record.payload["path"], "/one.txt");
    assert!(!page.has_before);
    assert!(!page.has_after);
}

#[test]
fn standalone_extension_writer_appends_without_hydrating_context_history() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("standalone-extensions.pact");
    let mut tree = ContextTree::with_id("standalone_extension_test").expect("tree");
    tree.insert(
        Component::from_component_value(&json!({
            "id": "standalone-visible",
            "componentType": "text_content",
            "content": "provider context stays intact"
        }))
        .expect("component"),
        "root",
    )
    .expect("stage context");
    tree.seal_staged(BoundaryKind::Adhoc)
        .expect("seal context")
        .expect("context commit");
    tree.save_file(&path).expect("save baseline");
    drop(tree);

    crate::tests::instrumentation::reset_ledger_hydration_count();
    let writer = PactExtensionWriter::open(&path, None).expect("open writer");
    let commit = writer
        .append(vec![record("standalone-change", "/standalone.txt")])
        .expect("append extension");

    assert_eq!(crate::tests::instrumentation::ledger_hydration_count(), 0);
    let handle = PactFileReadHandle::open(&path, None).expect("read handle");
    assert_eq!(
        handle
            .extension("standalone-change")
            .expect("extension")
            .revision,
        commit.revision
    );
    let reopened = ContextTree::open_file(&path, None).expect("reopen context");
    assert!(
        serde_json::to_string(&reopened.view().expect("view"))
            .expect("encode")
            .contains("provider context stays intact")
    );
}

#[test]
fn standalone_extension_writer_survives_automatic_compaction() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("standalone-extension-compaction.pact");
    let mut tree = ContextTree::with_id("standalone_extension_compaction").expect("tree");
    tree.save_file(&path).expect("save baseline");
    drop(tree);
    let writer = PactExtensionWriter::open(&path, None).expect("open writer");

    for index in 0..40 {
        writer
            .append(vec![record(
                &format!("standalone-{index}"),
                &format!("/{index}.txt"),
            )])
            .expect("append extension");
    }

    let handle = PactFileReadHandle::open(&path, None).expect("read handle");
    let page = handle
        .extensions(Some("pactree.fs.change"), None, None, "before", 80)
        .expect("extension page");
    assert_eq!(page.rows.len(), 40);
    assert_eq!(
        handle
            .extension("standalone-0")
            .expect("oldest direct record")
            .revision,
        1
    );
    assert_eq!(
        ContextTree::open_file(&path, None)
            .expect("reopen context")
            .view()
            .expect("view")
            .head_revision,
        40
    );
}

#[test]
fn extension_pages_use_stable_logical_cursors() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("extension-pages.pact");
    let mut tree = ContextTree::with_id("extension_page_test").expect("tree");
    tree.save_file(&path).expect("save baseline");
    for (id, name) in [("c1", "one"), ("c2", "two"), ("c3", "three")] {
        tree.stage_extensions(vec![record(id, &format!("/{name}.txt"))])
            .expect("stage extension");
        tree.seal_staged(BoundaryKind::Adhoc)
            .expect("seal extension")
            .expect("commit");
    }

    let handle = PactFileReadHandle::open(&path, None).expect("open read handle");
    let latest = handle
        .extensions(Some("pactree.fs.change"), None, None, "before", 2)
        .expect("latest page");
    assert_eq!(
        latest
            .rows
            .iter()
            .map(|row| row.record.record_id.as_str())
            .collect::<Vec<_>>(),
        ["c2", "c3"]
    );
    assert!(latest.has_before);
    let older = handle
        .extensions(
            Some("pactree.fs.change"),
            None,
            latest.before_cursor.as_ref(),
            "before",
            2,
        )
        .expect("older page");
    assert_eq!(older.rows[0].record.record_id, "c1");
    assert!(!older.has_before);
    assert!(older.has_after);
}

#[test]
fn extension_windows_can_be_pinned_to_an_earlier_branch_revision() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("extension-revision.pact");
    let mut tree = ContextTree::with_id("extension_revision_test").expect("tree");
    tree.save_file(&path).expect("save baseline");
    for (id, name) in [("old", "old"), ("new", "new")] {
        tree.stage_extensions(vec![record(id, &format!("/{name}.txt"))])
            .expect("stage extension");
        tree.seal_staged(BoundaryKind::Adhoc)
            .expect("seal extension")
            .expect("commit");
    }

    let handle = PactFileReadHandle::open(&path, None).expect("open read handle");
    let page = handle
        .extensions_at(Some("pactree.fs.change"), None, None, "before", 10, Some(1))
        .expect("revision-pinned page");

    assert_eq!(
        page.rows
            .iter()
            .map(|row| row.record.record_id.as_str())
            .collect::<Vec<_>>(),
        ["old"]
    );
    assert!(handle.extension_at("old", Some(1)).is_ok());
    assert!(handle.extension_at("new", Some(1)).is_err());
}

#[test]
fn extension_secondary_keys_page_exactly_and_record_ids_resolve_directly() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("extension-secondary.pact");
    let mut tree = ContextTree::with_id("extension_secondary_test").expect("tree");
    tree.save_file(&path).expect("save baseline");

    for (id, path_key) in [("a1", "/a"), ("b1", "/b"), ("a2", "/a")] {
        let mut item = record(id, path_key);
        item.index_keys = vec![format!("path:{path_key}")];
        tree.stage_extensions(vec![item]).expect("stage extension");
        tree.seal_staged(BoundaryKind::Adhoc)
            .expect("seal extension")
            .expect("commit");
    }

    let handle = PactFileReadHandle::open(&path, None).expect("open read handle");
    let latest = handle
        .extensions(
            Some("pactree.fs.change"),
            Some("path:/a"),
            None,
            "before",
            1,
        )
        .expect("latest keyed page");
    assert_eq!(latest.index_key.as_deref(), Some("path:/a"));
    assert_eq!(latest.rows[0].record.record_id, "a2");
    assert!(latest.has_before);

    let older = handle
        .extensions(
            Some("pactree.fs.change"),
            Some("path:/a"),
            latest.before_cursor.as_ref(),
            "before",
            1,
        )
        .expect("older keyed page");
    assert_eq!(older.rows[0].record.record_id, "a1");
    assert!(!older.has_before);
    assert_eq!(
        handle
            .extension("b1")
            .expect("direct record")
            .record
            .payload["path"],
        "/b"
    );
}

#[test]
fn extension_cursor_record_identity_cannot_alias_another_stream() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("extension-cursor-identity.pact");
    let mut tree = ContextTree::with_id("extension_cursor_identity_test").expect("tree");
    tree.save_file(&path).expect("save baseline");
    tree.stage_extensions(vec![record("actual", "/a")])
        .expect("stage extension");
    tree.seal_staged(BoundaryKind::Adhoc)
        .expect("seal extension")
        .expect("commit");

    let handle = PactFileReadHandle::open(&path, None).expect("open read handle");
    let page = handle
        .extensions(Some("pactree.fs.change"), None, None, "before", 1)
        .expect("page");
    let mut cursor = page.before_cursor.expect("cursor");
    cursor.record_id = "different".to_string();
    let error = handle
        .extensions(Some("pactree.fs.change"), None, Some(&cursor), "before", 1)
        .expect_err("mismatched cursor must fail");
    assert!(error.to_string().contains("cursor record"));
}

#[test]
fn duplicate_extension_ids_fail_before_commit() {
    let mut tree = ContextTree::with_id("duplicate_extension_test").expect("tree");
    let error = tree
        .stage_extensions(vec![record("same", "/a"), record("same", "/b")])
        .expect_err("duplicates must fail");
    assert!(
        error
            .to_string()
            .contains("duplicate Pact extension record id")
    );
    assert!(!tree.has_staged());
}

#[test]
fn extensions_join_context_mutations_and_survive_baseline_rewrite() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("joined.pact");
    let rewritten = temp.path().join("joined-rewritten.pact");
    let mut tree = ContextTree::with_id("joined_extension_test").expect("tree");
    tree.save_file(&source).expect("save baseline");

    tree.stage_extensions(vec![record("joined", "/joined.txt")])
        .expect("stage extension");
    tree.insert(
        Component::from_component_value(&json!({
            "id": "placeholder",
            "componentType": "text_content",
            "content": "provider-visible"
        }))
        .expect("component"),
        "root",
    )
    .expect("stage context mutation");
    let commit = tree
        .seal_staged(BoundaryKind::Adhoc)
        .expect("seal joined transaction")
        .expect("commit");

    let mut reopened = ContextTree::open_file(&source, Some("main")).expect("reopen");
    let visible = serde_json::to_string(&reopened.view().expect("view")).expect("encode view");
    assert!(visible.contains("provider-visible"));
    assert!(!visible.contains("pactree.fs.change"));
    reopened.save_file(&rewritten).expect("rewrite baseline");

    let handle = PactFileReadHandle::open(&rewritten, None).expect("open rewritten");
    let page = handle
        .extensions(Some("pactree.fs.change"), None, None, "before", 10)
        .expect("read rewritten extension index");
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].revision, commit.revision);
    assert_eq!(page.rows[0].record.record_id, "joined");
    assert_eq!(
        handle.extension("joined").expect("direct rewritten record"),
        page.rows[0]
    );
}

#[test]
fn extension_index_stays_pageable_across_many_large_checkpoint_rows() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("many-extensions.pact");
    let mut tree = ContextTree::with_id("many_extension_test").expect("tree");
    tree.save_file(&path).expect("save baseline");

    for index in 0..64_u64 {
        let mut checkpoint = record(&format!("checkpoint-{index}"), "/workspace.txt");
        checkpoint.kind = "pactree.fs.checkpoint".to_string();
        checkpoint.schema = "pactree.fs.checkpoint.v1".to_string();
        checkpoint.payload = json!({
            "manifest_ref": format!("pfs_blake3_{}", "a".repeat(64)),
            "metadata": { "fixture": "x".repeat(1200), "index": index },
        });
        tree.stage_extensions(vec![checkpoint])
            .expect("stage checkpoint");
        tree.seal_staged(BoundaryKind::Adhoc)
            .expect("seal checkpoint")
            .expect("commit checkpoint");
    }

    let handle = PactFileReadHandle::open(&path, None).expect("open handle");
    let mut cursor = None;
    let mut ids = Vec::new();
    loop {
        let page = handle
            .extensions(
                Some("pactree.fs.checkpoint"),
                None,
                cursor.as_ref(),
                "before",
                7,
            )
            .expect("page extensions");
        ids.extend(page.rows.iter().map(|row| row.record.record_id.clone()));
        if !page.has_before {
            break;
        }
        cursor = page.before_cursor;
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 64);
}

#[test]
fn pxr1_extension_reads_stay_partial_without_ledger_hydration() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("pxr1-partial.pact");
    let mut writer =
        crate::PactAppendWriter::open(&path, "main", crate::PactMemoryOptions::default())
            .expect("open writer");
    writer.set_automatic_maintenance(false);
    let mut prev_cp = None;
    for batch_idx in 0..8_u32 {
        let mut records = Vec::with_capacity(20);
        for item_idx in 0..20_u32 {
            let mut rec = PactExtensionRecord::new(
                "nexus.recording.hook.v1",
                "nexus.recording.hook.v1",
                format!("rec_{batch_idx:02}_{item_idx:02}"),
                json!({
                    "batch": batch_idx,
                    "item": item_idx,
                    "body": format!("chunk-{batch_idx}-{item_idx}-{}", "x".repeat(512)),
                }),
            );
            rec.index_keys = vec!["session:partial".to_string()];
            records.push(rec);
        }
        let next_cp = Some(format!("cp-{batch_idx}"));
        writer
            .append_extensions(crate::PactAppendExtensionBatch {
                source: "session:partial".to_string(),
                batch_id: format!("b-{batch_idx}"),
                expected: writer.version().clone(),
                previous_checkpoint: prev_cp.clone(),
                checkpoint: next_cp.clone(),
                records,
            })
            .expect("append");
        prev_cp = next_cp;
    }
    writer.maintain().expect("maintain");
    writer.close();

    crate::tests::instrumentation::reset_ledger_hydration_count();
    let handle = PactFileReadHandle::open(&path, Some("main")).expect("open");
    let page = handle
        .extensions(
            Some("nexus.recording.hook.v1"),
            Some("session:partial"),
            None,
            "before",
            5,
        )
        .expect("page");
    assert_eq!(page.rows.len(), 5);
    assert_eq!(page.rows[4].record.record_id, "rec_07_19");
    assert_eq!(
        handle
            .extension("rec_02_10")
            .expect("direct")
            .record
            .payload["batch"],
        json!(2)
    );
    assert_eq!(crate::tests::instrumentation::ledger_hydration_count(), 0);
}

#[test]
fn extension_reader_decodes_uncompressed_and_pzs2_index_values() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("uncompressed-compat.pact");
    let mut tree = ContextTree::with_id("uncompressed_compat_test").expect("tree");
    tree.save_file(&path).expect("save baseline");
    drop(tree);
    let writer = PactExtensionWriter::open(&path, None).expect("open writer");
    let mut item = record("uncompressed-1", "/uncompressed.txt");
    item.index_keys = vec!["path:/uncompressed.txt".to_string()];
    let commit = writer.append(vec![item.clone()]).expect("append extension");

    let snapshot = crate::pact_file::snapshot::Snapshot::open(
        &path,
        std::sync::Arc::new(crate::pact_file::backend::IoCounterSet::default()),
    )
    .expect("snapshot");
    let pxr1_bytes = crate::pact_file::index::encode_extension_ref(commit.revision, 0);
    let mut cache = crate::pact_file::extension::ExtensionTxCache::default();
    let from_pxr1 = crate::pact_file::extension::resolve_index_value(
        &snapshot,
        "main",
        &pxr1_bytes,
        &mut cache,
    )
    .expect("resolve PXR1");
    let uncompressed_indexed = crate::extension::IndexedExtensionValue {
        branch_id: "main".to_string(),
        revision: commit.revision,
        ordinal: 0,
        transaction_id: commit.transaction_id.clone(),
        record: from_pxr1.record.clone(),
    };
    let uncompressed_json = serde_json::to_vec(&uncompressed_indexed).expect("uncompressed json");
    let pzs2_bytes = crate::pact_file::codec::compressed_payload(&uncompressed_json).expect("pzs2");
    let uncompressed_locator = serde_json::to_vec(&crate::extension::IndexedExtensionLocator {
        record_id: "uncompressed-1".to_string(),
    })
    .expect("locator");
    let from_uncompressed_json = crate::pact_file::extension::resolve_index_value(
        &snapshot,
        "main",
        &uncompressed_json,
        &mut cache,
    )
    .expect("resolve uncompressed json");
    let from_pzs2 = crate::pact_file::extension::resolve_index_value(
        &snapshot,
        "main",
        &pzs2_bytes,
        &mut cache,
    )
    .expect("resolve PZS2");
    let from_locator = crate::pact_file::extension::resolve_index_value(
        &snapshot,
        "main",
        &uncompressed_locator,
        &mut cache,
    )
    .expect("resolve locator");

    assert_eq!(from_pxr1, from_uncompressed_json);
    assert_eq!(from_pxr1, from_pzs2);
    assert_eq!(from_pxr1, from_locator);
    assert_eq!(from_pxr1.record.record_id, "uncompressed-1");
}

#[test]
fn extension_records_auto_stamp_created_at_ns_across_append_and_stage() {
    let temp = tempfile::tempdir().expect("tempdir");

    // 1. PactExtensionWriter::append stamps created_at_ns automatically and preserves explicit timestamps.
    let writer_path = temp.path().join("ext-writer-ts.pact");
    let mut tree = ContextTree::with_id("ext_writer_ts_test").expect("tree");
    tree.save_file(&writer_path).expect("save baseline");
    drop(tree);

    let before = crate::components::now_created_at_ns();
    let writer = PactExtensionWriter::open(&writer_path, None).expect("open writer");
    let auto_rec = record("auto-writer", "/auto.txt");
    let mut explicit_rec = record("explicit-writer", "/explicit.txt");
    explicit_rec.created_at_ns = Some(1_700_000_000_123_456_789);
    writer
        .append(vec![auto_rec, explicit_rec])
        .expect("append extension batch");
    let after = crate::components::now_created_at_ns();

    let handle = PactFileReadHandle::open(&writer_path, None).expect("open handle");
    let auto_row = handle.extension("auto-writer").expect("read auto row");
    let auto_ts = auto_row
        .created_at_ns
        .expect("auto-stamped row created_at_ns");
    assert_eq!(auto_row.record.created_at_ns, Some(auto_ts));
    assert!(
        auto_ts >= before && auto_ts <= after,
        "ts={auto_ts} not in [{before}, {after}]"
    );

    let explicit_row = handle
        .extension("explicit-writer")
        .expect("read explicit row");
    assert_eq!(explicit_row.created_at_ns, Some(1_700_000_000_123_456_789));
    assert_eq!(
        explicit_row.record.created_at_ns,
        Some(1_700_000_000_123_456_789)
    );

    // 2. ContextTree::stage_extensions stamps created_at_ns automatically.
    let staged_path = temp.path().join("ext-staged-ts.pact");
    let mut staged_tree = ContextTree::with_id("ext_staged_ts_test").expect("tree");
    staged_tree.save_file(&staged_path).expect("save baseline");
    let stage_before = crate::components::now_created_at_ns();
    staged_tree
        .stage_extensions(vec![record("auto-staged", "/staged.txt")])
        .expect("stage extension");
    staged_tree
        .seal_staged(BoundaryKind::Adhoc)
        .expect("seal staged")
        .expect("commit staged");
    let stage_after = crate::components::now_created_at_ns();

    let staged_handle = PactFileReadHandle::open(&staged_path, None).expect("open staged handle");
    let staged_row = staged_handle.extension("auto-staged").expect("read staged");
    let staged_ts = staged_row.created_at_ns.expect("staged row created_at_ns");
    assert_eq!(staged_row.record.created_at_ns, Some(staged_ts));
    assert!(staged_ts >= stage_before && staged_ts <= stage_after);

    // 3. PactAppendWriter::append_extensions stamps created_at_ns and preserves retry idempotency.
    let append_path = temp.path().join("ext-append-ts.pact");
    let mut append_writer =
        crate::PactAppendWriter::open(&append_path, "main", crate::PactMemoryOptions::default())
            .expect("open append writer");
    let append_before = crate::components::now_created_at_ns();
    let batch = crate::PactAppendExtensionBatch {
        source: "nexus-hook:test".to_string(),
        batch_id: "batch-ts-1".to_string(),
        expected: append_writer.version().clone(),
        previous_checkpoint: None,
        checkpoint: Some("cp-1".to_string()),
        records: vec![PactExtensionRecord::new(
            "nexus.recording.hook.v1",
            "nexus.recording.hook.v1",
            "hook_ts_1",
            json!({"text": "hello"}),
        )],
    };
    let first = append_writer
        .append_extensions(batch.clone())
        .expect("first append");
    let append_after = crate::components::now_created_at_ns();
    let retry = append_writer
        .append_extensions(batch)
        .expect("idempotent retry");
    assert_eq!(
        retry,
        crate::PactAppendExtensionOutcome::AlreadyCommitted(first.receipt().unwrap().clone())
    );
    append_writer.close();

    let append_handle = PactFileReadHandle::open(&append_path, Some("main")).expect("open");
    let page = append_handle
        .extensions(Some("nexus.recording.hook.v1"), None, None, "before", 10)
        .expect("page");
    assert_eq!(page.rows.len(), 1);
    let append_row = &page.rows[0];
    let append_ts = append_row
        .created_at_ns
        .expect("append_extensions created_at_ns");
    assert_eq!(append_row.record.created_at_ns, Some(append_ts));
    assert!(append_ts >= append_before && append_ts <= append_after);
    // Serialized row JSON exposes created_at_ns at both row and record level (for Python bindings).
    let serialized = serde_json::to_value(append_row).expect("serialize row");
    assert_eq!(serialized["created_at_ns"], json!(append_ts));
    assert_eq!(serialized["record"]["created_at_ns"], json!(append_ts));
}

#[test]
fn pre_timestamp_pact_file_without_extension_created_at_ns_reads_with_none() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("pre-timestamp-no-ts.pact");
    let mut tree = ContextTree::with_id("pre_timestamp_no_ts_test").expect("tree");
    tree.save_file(&path).expect("save baseline");
    drop(tree);

    // Commit a raw pre-change extension record whose JSON omits `created_at_ns` completely.
    let snapshot = crate::pact_file::snapshot::Snapshot::open(
        &path,
        std::sync::Arc::new(crate::pact_file::backend::IoCounterSet::default()),
    )
    .expect("snapshot");
    let mut metadata = snapshot.metadata().expect("metadata");
    let from_rev = snapshot
        .branch_head("main")
        .expect("branch head")
        .expect("main");
    let rev = from_rev + 1;
    let tx_id = format!("tx_ext_main_{rev}");
    let older_record_json = json!([{
        "schema": "nexus.recording.hook.v1",
        "kind": "nexus.recording.hook.v1",
        "record_id": "pre_ts_hook_1",
        "payload": { "text": "old message" },
        "content_refs": [],
        "external_refs": [],
        "index_keys": ["session:pre-ts"]
    }]);
    let public_trace = crate::store::PactTransactionTrace {
        schema: crate::store::TRANSACTION_TRACE_SCHEMA.to_string(),
        root_id: metadata.root_id.clone(),
        branch_id: "main".to_string(),
        transaction_id: tx_id.clone(),
        authored_ref: crate::store::PactRef {
            root_id: metadata.root_id.clone(),
            branch_id: "main".to_string(),
            revision: Some(from_rev),
            transaction_id: Some(tx_id.clone()),
            component_id: None,
            content_ref: None,
        },
        pre_request_ref: crate::store::PactRef {
            root_id: metadata.root_id.clone(),
            branch_id: "main".to_string(),
            revision: Some(from_rev),
            transaction_id: Some(tx_id.clone()),
            component_id: None,
            content_ref: None,
        },
        post_request_alteration_ref: crate::store::PactRef {
            root_id: metadata.root_id.clone(),
            branch_id: "main".to_string(),
            revision: Some(rev),
            transaction_id: Some(tx_id.clone()),
            component_id: None,
            content_ref: None,
        },
        request_ref: None,
        response_ref: None,
        post_response_alteration_ref: None,
        post_response_ref: Some(crate::store::PactRef {
            root_id: metadata.root_id.clone(),
            branch_id: "main".to_string(),
            revision: Some(rev),
            transaction_id: Some(tx_id.clone()),
            component_id: None,
            content_ref: None,
        }),
        alteration_ids: Vec::new(),
        commit: None,
        replay_trace: None,
        aux: std::collections::BTreeMap::from([
            (
                crate::PACT_EXTENSIONS_AUX_KEY.to_string(),
                older_record_json,
            ),
            ("boundary".to_string(), json!("adhoc")),
            ("applied".to_string(), json!(["extension_append"])),
            ("events".to_string(), json!([])),
        ]),
    };
    metadata.head_revisions.insert("main".to_string(), rev);
    metadata
        .head_transaction_ids
        .insert("main".to_string(), tx_id.clone());
    metadata.trace_count = metadata.trace_count.saturating_add(1);
    let mut tx = crate::pact_file::transaction::PactTransaction::new(
        tx_id,
        "main".to_string(),
        BoundaryKind::Adhoc,
        crate::transaction_trace::TransactionTrace {
            from_rev,
            to_rev: rev,
            ops: Vec::new(),
        },
        public_trace,
        Vec::new(),
    );
    tx.head_metadata = Some(metadata);
    crate::pact_file::log::commit_with_fault(
        &path,
        &tx,
        &crate::pact_file::backend::IoCounterSet::default(),
        None,
    )
    .expect("commit older extension tx");
    drop(snapshot);

    // 1. Old record reads cleanly with created_at_ns == None (and omits the key when serialized).
    let handle = PactFileReadHandle::open(&path, Some("main")).expect("open pre-ts file");
    let older_row = handle.extension("pre_ts_hook_1").expect("read older row");
    assert_eq!(older_row.created_at_ns, None);
    assert_eq!(older_row.record.created_at_ns, None);
    let older_json = serde_json::to_value(&older_row).expect("serialize older");
    assert!(older_json.get("created_at_ns").is_none());
    assert!(older_json["record"].get("created_at_ns").is_none());
    drop(handle);

    // 2. Appending a new record to the same file stamps created_at_ns while leaving the old row None.
    let writer = PactExtensionWriter::open(&path, Some("main")).expect("open writer");
    let mut fresh = PactExtensionRecord::new(
        "nexus.recording.hook.v1",
        "nexus.recording.hook.v1",
        "new_hook_2",
        json!({ "text": "new message" }),
    );
    fresh.index_keys = vec!["session:pre-ts".to_string()];
    writer.append(vec![fresh]).expect("append fresh");

    let reopened = PactFileReadHandle::open(&path, Some("main")).expect("reopen");
    let page = reopened
        .extensions(
            Some("nexus.recording.hook.v1"),
            Some("session:pre-ts"),
            None,
            "before",
            10,
        )
        .expect("page mixed");
    assert_eq!(page.rows.len(), 2);
    assert_eq!(page.rows[0].record.record_id, "pre_ts_hook_1");
    assert_eq!(page.rows[0].created_at_ns, None);
    assert_eq!(page.rows[1].record.record_id, "new_hook_2");
    assert!(page.rows[1].created_at_ns.unwrap_or(0) > 0);
    assert_eq!(
        page.rows[1].created_at_ns,
        page.rows[1].record.created_at_ns
    );
}

#[test]
fn deterministic_append_stamps_extension_after_messages_with_eager_parity() {
    use crate::{
        DeterministicAuthoringOptions, PactAppendBatch, PactAppendMessage, PactAppendWriter,
        PactAttrs, PactMemoryOptions,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("det-append-parity.pact");
    let det = DeterministicAuthoringOptions::new("det", 5_000, 10)
        .expect("deterministic authoring options");
    let mut writer = PactAppendWriter::open_with_deterministic_authoring(
        &path,
        "main",
        PactMemoryOptions::default(),
        det,
    )
    .expect("open deterministic writer");
    writer.set_automatic_maintenance(false);

    // Batch 1 goes through the eager path (genesis); Batch 2 goes through bounded AppendState::prepare.
    // An invalid empty-messages batch between Batch 2 and Batch 3 must NOT advance `identity`.
    for batch_idx in 1..=3_u64 {
        if batch_idx == 3 {
            let empty_err = writer.append(PactAppendBatch {
                source: "gateway".to_string(),
                batch_id: "b-empty".to_string(),
                expected: writer.version().clone(),
                previous_checkpoint: Some("cp-2".to_string()),
                checkpoint: Some("cp-empty".to_string()),
                messages: Vec::new(),
            });
            assert!(
                empty_err.is_err(),
                "empty batch must be rejected before stamping"
            );
        }
        let batch = PactAppendBatch {
            source: "gateway".to_string(),
            batch_id: format!("b-{batch_idx}"),
            expected: writer.version().clone(),
            previous_checkpoint: if batch_idx == 1 {
                None
            } else {
                Some(format!("cp-{}", batch_idx - 1))
            },
            checkpoint: Some(format!("cp-{batch_idx}")),
            messages: vec![PactAppendMessage {
                row_id: format!("row-{batch_idx}"),
                role: "user".to_string(),
                aux: PactAttrs::new(),
                parts: vec![
                    Component::from_component_value(
                        &json!({"componentType": "text_content", "content": format!("msg {batch_idx}")}),
                    )
                    .expect("text part"),
                ],
            }],
        };
        writer.append(batch).expect("append batch");
    }
    writer.close();

    let handle = PactFileReadHandle::open(&path, Some("main")).expect("open handle");
    let page = handle
        .extensions(
            Some(crate::append_writer::PACT_APPEND_RECEIPT_KIND),
            None,
            None,
            "after",
            10,
        )
        .expect("read receipts");
    assert_eq!(page.rows.len(), 3);
    let r1_ts = page.rows[0].created_at_ns.expect("eager receipt ts");
    let r2_ts = page.rows[1].created_at_ns.expect("bounded receipt 1 ts");
    let r3_ts = page.rows[2].created_at_ns.expect("bounded receipt 2 ts");
    // Exact eager-vs-bounded parity: both stamp the receipt AFTER the 5000 message at 5010.
    assert_eq!(r1_ts, 5_010);
    assert_eq!(r2_ts, 5_010);
    // Rejected empty batch did not consume a tick; Batch 3 message=5020, receipt=5030.
    assert_eq!(r3_ts, 5_030);

    // Verify bounded receipt timestamp is >= the message timestamp it receipts (never earlier).
    let tree = ContextTree::open_file(&path, Some("main")).expect("open tree");
    let view = tree.view().expect("view");
    let mut max_component_ts = 0_u64;
    fn collect_max_ts(val: &serde_json::Value, max_ts: &mut u64) {
        if let Some(obj) = val.as_object() {
            if let Some(ts) = obj.get("created_at_ns").and_then(|v| v.as_u64()) {
                *max_ts = (*max_ts).max(ts);
            }
            for child in obj.values() {
                collect_max_ts(child, max_ts);
            }
        } else if let Some(arr) = val.as_array() {
            for item in arr {
                collect_max_ts(item, max_ts);
            }
        }
    }
    let view_json = serde_json::to_value(&view).expect("view json");
    collect_max_ts(&view_json, &mut max_component_ts);
    assert!(
        r3_ts >= max_component_ts,
        "bounded receipt created_at_ns ({r3_ts}) must not precede message component created_at_ns ({max_component_ts})"
    );
}
