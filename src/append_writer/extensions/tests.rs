use super::*;

#[test]
fn receipt_read_failure_after_neutral_publication_requires_reconciliation() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("receipt.pact");
    let mut writer = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    writer.set_automatic_maintenance(false);
    let batch = request(&writer, "event");
    writer.set_fault_point(Some(FaultPoint::BeforeNeutralReceiptRead));
    assert!(matches!(
        writer.append_extensions(batch.clone()),
        Err(PactAppendFailure::OutcomeUnknown { .. })
    ));
    assert!(matches!(
        writer.append_extensions(batch.clone()),
        Err(PactAppendFailure::ResourceUnavailable(_))
    ));
    drop(writer);
    let mut reopened = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    assert!(matches!(
        reopened.append_extensions(batch),
        Ok(PactAppendExtensionOutcome::AlreadyCommitted(_))
    ));
    assert_eq!(reopened.version().revision, 1);
}

#[test]
fn neutral_append_walks_history_once_per_open_not_per_commit() {
    use crate::tests::instrumentation::APPEND_HISTORY_SCANS as scans;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("recording.pact");
    for pass in 0..2 {
        scans.set(0);
        let mut writer =
            PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
        writer.set_automatic_maintenance(false);
        assert_eq!(scans.get(), 1, "cold validation still runs");
        for i in 0..6 {
            let batch = request(&writer, &format!("e{pass}-{i}"));
            let out = writer.append_extensions(batch.clone()).unwrap();
            assert_eq!(
                writer.append_extensions(batch).unwrap(),
                PactAppendExtensionOutcome::AlreadyCommitted(out.receipt().unwrap().clone())
            );
        }
        assert_eq!(scans.get(), 1, "neutral publication replayed the branch");
    }
}

fn request(writer: &PactAppendWriter, id: &str) -> PactAppendExtensionBatch {
    PactAppendExtensionBatch {
        source: "gateway".to_string(),
        batch_id: id.to_string(),
        expected: writer.version().clone(),
        previous_checkpoint: None,
        checkpoint: None,
        records: vec![PactExtensionRecord::new(
            "nexus.event",
            "nexus.event.v1",
            id,
            json!({"event": id}),
        )],
    }
}

#[test]
fn extension_publication_faults_keep_evidence_receipt_and_checkpoint_atomic() {
    for fault in [
        FaultPoint::DirectoryWritten,
        FaultPoint::AllocatorWritten,
        FaultPoint::RecordsWritten,
        FaultPoint::DataSynced,
        FaultPoint::RootSlotWritten,
        FaultPoint::RootSynced,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fault.pact");
        let mut writer =
            PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
        writer.set_automatic_maintenance(false);
        writer.set_fault_point(Some(fault));
        let batch = request(&writer, "b1");
        let error = writer.append_extensions(batch.clone()).unwrap_err();
        if matches!(fault, FaultPoint::RootSlotWritten | FaultPoint::RootSynced) {
            assert!(
                matches!(error, PactAppendFailure::OutcomeUnknown { .. }),
                "{fault:?}: {error}"
            );
            assert!(matches!(
                writer.append_extensions(batch.clone()),
                Err(PactAppendFailure::ResourceUnavailable(_))
            ));
            writer.close();
            let mut writer =
                PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
            let receipt = writer.lookup("gateway", "b1").unwrap().unwrap();
            assert_eq!(
                writer.append_extensions(batch).unwrap(),
                PactAppendExtensionOutcome::AlreadyCommitted(receipt)
            );
            assert_eq!(writer.version().revision, 1);
        } else {
            assert!(
                matches!(error, PactAppendFailure::RejectedIo(_)),
                "{fault:?}: {error}"
            );
            assert_eq!(writer.version().revision, 0);
            assert_eq!(writer.latest_receipt("gateway").unwrap(), None);
            assert!(
                crate::PactFileReadHandle::open(&path, None)
                    .unwrap()
                    .extension("b1")
                    .is_err()
            );
            writer.set_fault_point(None);
            assert!(matches!(
                writer.append_extensions(batch).unwrap(),
                PactAppendExtensionOutcome::Committed(_)
            ));
        }
        let reader = crate::PactFileReadHandle::open(&path, None).unwrap();
        assert_eq!(
            reader
                .extensions(Some("nexus.event"), None, None, "after", 10)
                .unwrap()
                .rows
                .len(),
            1
        );
    }
}

#[test]
fn extension_only_publication_has_no_context_ops_and_retries_across_repack() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("bounded.pact");
    let mut writer = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    writer.set_automatic_maintenance(false);
    let first = request(&writer, "z");
    crate::tests::instrumentation::reset_ledger_hydration_count();
    let receipt = writer
        .append_extensions(first.clone())
        .unwrap()
        .receipt()
        .unwrap()
        .clone();
    for id in ["a", "m", "b"] {
        let request = request(&writer, id);
        writer.append_extensions(request).unwrap();
        let transaction = writer.pinned.snapshot.latest_transaction().unwrap();
        assert!(transaction.trace.ops.is_empty());
        assert!(transaction.new_content.is_empty());
    }
    writer.set_maintenance_policy(MaintenancePolicy {
        max_hot_segments: 0,
        max_derived_amplification_permille: 0,
        max_dead_page_permille: 0,
    });
    assert!(writer.maintain().unwrap().repacked);
    assert_eq!(
        writer.append_extensions(first).unwrap(),
        PactAppendExtensionOutcome::AlreadyCommitted(receipt)
    );
    assert_eq!(crate::tests::instrumentation::ledger_hydration_count(), 0);
    assert_eq!(writer.version().revision, 4);
}

#[test]
fn neutral_digest_cannot_impersonate_message_batch_or_native_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("namespace.pact");
    let mut writer = PactAppendWriter::open(&path, "main", PactMemoryOptions::default()).unwrap();
    let message = PactAppendBatch {
        source: "gateway".to_string(),
        batch_id: "shared".to_string(),
        expected: writer.version().clone(),
        previous_checkpoint: None,
        checkpoint: None,
        messages: vec![PactAppendMessage {
            row_id: "event".to_string(),
            role: "user".to_string(),
            aux: PactAttrs::new(),
            parts: vec![
                Component::from_component_value(
                    &json!({"componentType": "text_content", "content": "real user"}),
                )
                .unwrap(),
            ],
        }],
    };
    writer.append(message).unwrap();
    let same_key = request(&writer, "shared");
    assert!(matches!(
        writer.append_extensions(same_key),
        Err(PactAppendFailure::IdempotencyConflict)
    ));
    for field in ["kind", "schema", "id", "key"] {
        let mut batch = request(&writer, "new");
        match field {
            "kind" => batch.records[0].kind = PACT_APPEND_RECEIPT_KIND.to_string(),
            "schema" => batch.records[0].schema = PACT_APPEND_RECEIPT_KIND.to_string(),
            "id" => batch.records[0].record_id = record_id("gateway", "fake"),
            _ => batch.records[0].index_keys = vec![source_key("gateway")],
        }
        assert!(
            matches!(
                writer.append_extensions(batch),
                Err(PactAppendFailure::InvalidInput(_))
            ),
            "{field}"
        );
    }
    assert_eq!(writer.version().revision, 1);
}
