//! Provider-invisible evidence, co-published with a native exact-retry receipt.

use super::*;

#[cfg(test)]
mod tests;

pub const PACT_APPEND_EXTENSIONS_CAPABILITY: &str = "pact.append.extensions.v1";
pub const PACT_APPEND_EXTENSIONS_REQUEST_SCHEMA: &str = "pactree.append.extensions.request.v1";

/// An extension-only batch. `row_ids` in its receipt are the ordered record IDs.
/// It deliberately has no message/component/context-operation input.
#[derive(Clone, Debug)]
pub struct PactAppendExtensionBatch {
    pub source: String,
    pub batch_id: String,
    pub expected: PactFileVersion,
    pub previous_checkpoint: Option<String>,
    pub checkpoint: Option<String>,
    pub records: Vec<PactExtensionRecord>,
}

fn request_digest(
    identity: &str,
    branch: &str,
    batch: &PactAppendExtensionBatch,
) -> PactResult<[u8; 32]> {
    let mut value = json!({
        "schema": PACT_APPEND_EXTENSIONS_REQUEST_SCHEMA,
        "file_identity": identity, "branch_id": branch,
        "source": batch.source, "batch_id": batch.batch_id,
        "previous_checkpoint": batch.previous_checkpoint, "checkpoint": batch.checkpoint,
        "records": batch.records,
    });
    // Map order is not semantic; array order, JSON types and every record field are.
    value.sort_all_objects();
    let mut writer = HashWriter(blake3::Hasher::new());
    serde_json::to_writer(&mut writer, &value)
        .map_err(|error| PactError::codec(format!("encode extension append request: {error}")))?;
    Ok(*writer.0.finalize().as_bytes())
}

fn record_content_digest(record: &PactExtensionRecord) -> PactResult<[u8; 32]> {
    let mut value = json!({
        "schema": record.schema,
        "kind": record.kind,
        "record_id": record.record_id,
        "payload": record.payload,
        "content_refs": record.content_refs,
        "external_refs": record.external_refs,
        "index_keys": record.index_keys,
    });
    // Compare canonical record content without write-time created_at_ns.
    value.sort_all_objects();
    let mut writer = HashWriter(blake3::Hasher::new());
    serde_json::to_writer(&mut writer, &value)
        .map_err(|error| PactError::codec(format!("encode extension record: {error}")))?;
    Ok(*writer.0.finalize().as_bytes())
}

impl PactAppendWriter {
    /// Look up a single extension record by ID using the primary record index.
    pub fn lookup_extension(
        &self,
        record_id: &str,
    ) -> Result<Option<PactExtensionRecord>, PactAppendFailure> {
        if self.reconciliation_required {
            return Err(PactAppendFailure::ResourceUnavailable(
                "the writer must be reopened after an unknown publication outcome".to_string(),
            ));
        }
        match crate::pact_file::extension::record(&self.pinned.snapshot, &self.branch_id, record_id)
        {
            Ok(row) => Ok(Some(row.record)),
            Err(PactError::NotFound(_)) => Ok(None),
            Err(error) => Err(map_precommit(error)),
        }
    }

    /// Publish neutral records and a full native receipt in one root transaction.
    /// Exact retry precedes expected-version/checkpoint checks; uncertain publication
    /// blocks both append APIs until reopen. No ContextTree authoring is involved.
    ///
    /// Per-record idempotency uses the primary record index: records already present
    /// with identical canonical content (excluding `created_at_ns`) are skipped; any
    /// record whose existing content differs rejects the whole batch with
    /// `IdempotencyConflict`. When every record is already present, no new revision
    /// is written and `AlreadyCommitted` is returned.
    pub fn append_extensions(
        &mut self,
        batch: PactAppendExtensionBatch,
    ) -> Result<PactAppendOutcome, PactAppendFailure> {
        if self.reconciliation_required {
            return Err(PactAppendFailure::ResourceUnavailable(
                "the writer must be reopened after an unknown publication outcome".to_string(),
            ));
        }
        for (label, value) in [("source", &batch.source), ("batch_id", &batch.batch_id)] {
            if value.is_empty() || value.contains('\0') {
                return Err(PactAppendFailure::InvalidInput(format!(
                    "{label} must be a nonempty string without NUL"
                )));
            }
        }
        crate::extension::validate_extension_batch(&batch.records).map_err(map_precommit)?;
        for record in &batch.records {
            if record.kind.starts_with("pactree.append.")
                || record.schema.starts_with("pactree.append.")
                || record.record_id.starts_with("pactree.append.")
                || record.index_keys.iter().any(|key| {
                    ["batch:", "source:", "row:"]
                        .iter()
                        .any(|prefix| key.starts_with(prefix))
                })
            {
                return Err(PactAppendFailure::InvalidInput(
                    "extension records cannot use the native append receipt namespace".to_string(),
                ));
            }
        }
        if batch.expected.branch_id != self.branch_id {
            return Err(PactAppendFailure::Conflict {
                actual: self.version.clone(),
            });
        }
        let identity = hex(&self.version.file_identity);
        let digest = request_digest(&identity, &self.branch_id, &batch).map_err(map_precommit)?;
        if let Some(receipt) = self.lookup(&batch.source, &batch.batch_id)? {
            if receipt.request_digest == digest {
                return Ok(PactAppendOutcome::AlreadyCommitted(receipt));
            }
            return Err(PactAppendFailure::IdempotencyConflict);
        }
        if batch.expected != self.version
            || batch.previous_checkpoint != self.checkpoint(&batch.source)?
        {
            return Err(PactAppendFailure::Conflict {
                actual: self.version.clone(),
            });
        }
        let mut cache = crate::pact_file::extension::ExtensionTxCache::default();
        let mut new_records = Vec::with_capacity(batch.records.len());
        let mut first_existing_tx: Option<String> = None;
        for record in batch.records {
            match crate::pact_file::extension::record_at_with_cache(
                &self.pinned.snapshot,
                &self.branch_id,
                &record.record_id,
                None,
                &mut cache,
            ) {
                Ok(existing) => {
                    let existing_digest =
                        record_content_digest(&existing.record).map_err(map_precommit)?;
                    let incoming_digest = record_content_digest(&record).map_err(map_precommit)?;
                    if existing_digest != incoming_digest {
                        return Err(PactAppendFailure::IdempotencyConflict);
                    }
                    if first_existing_tx.is_none() {
                        first_existing_tx = Some(existing.transaction_id);
                    }
                }
                Err(PactError::NotFound(_)) => {
                    if self
                        .row_is_recorded(&batch.source, &record.record_id)
                        .map_err(map_precommit)?
                    {
                        return Err(PactAppendFailure::IdempotencyConflict);
                    }
                    new_records.push(record);
                }
                Err(error) => return Err(map_precommit(error)),
            }
        }
        if new_records.is_empty() {
            let receipt = PactAppendReceipt {
                version: self.version.clone(),
                transaction_id: first_existing_tx.unwrap_or_default(),
                source: batch.source,
                batch_id: batch.batch_id,
                request_digest: digest,
                checkpoint: batch.previous_checkpoint,
                row_ids: Vec::new(),
            };
            return Ok(PactAppendOutcome::AlreadyCommitted(receipt));
        }
        let revision = self.version.revision.checked_add(1).ok_or_else(|| {
            PactAppendFailure::FormatLimit("branch revision overflow".to_string())
        })?;
        let generation = self.version.generation.checked_add(1).ok_or_else(|| {
            PactAppendFailure::FormatLimit("file generation overflow".to_string())
        })?;
        let transaction_id = format!("tx_{}_{}", self.branch_id, revision);
        let row_ids = new_records
            .iter()
            .map(|record| record.record_id.clone())
            .collect::<Vec<_>>();
        let mut receipt = PactExtensionRecord::new(
            PACT_APPEND_RECEIPT_KIND,
            PACT_APPEND_RECEIPT_KIND,
            record_id(&batch.source, &batch.batch_id),
            json!({
                "schema": PACT_APPEND_RECEIPT_KIND, "request_digest": hex(&digest),
                "file_identity": identity, "branch_id": self.branch_id,
                "generation": generation, "revision": revision, "transaction_id": transaction_id,
                "source": batch.source, "batch_id": batch.batch_id,
                "previous_checkpoint": batch.previous_checkpoint, "checkpoint": batch.checkpoint,
                "row_ids": row_ids,
            }),
        );
        receipt.index_keys = vec![
            batch_key(&batch.source, &batch.batch_id),
            source_key(&batch.source),
        ];
        receipt
            .index_keys
            .extend(row_ids.iter().map(|id| row_key(&batch.source, id)));
        let mut records = new_records;
        records.push(receipt);
        // Stamp monotonic creation time on every extension record automatically
        // AFTER request_digest/idempotency checks so exact retries stay idempotent.
        crate::extension::stamp_extension_timestamps_with(&mut records, || {
            self.identity.next_timestamp_ns()
        });
        // Includes receipt bytes, receipt keys and the reserved record slot in admission.
        crate::extension::validate_extension_batch(&records).map_err(map_precommit)?;
        let state = self.neutral_head.as_mut().ok_or_else(|| {
            PactAppendFailure::ResourceUnavailable(
                "neutral head unavailable; reopen the writer".to_owned(),
            )
        })?;
        let prepared = state
            .prepare_extensions(&self.pinned.snapshot, &self.options, records)
            .map_err(map_precommit)?;
        match crate::pact_file::append_commit::publish_head(
            &self.path,
            &self.pinned,
            state,
            &[],
            &prepared,
            &self.options,
            &self.counters,
            self.fault,
        ) {
            Ok(published) => {
                // Only our validated, freshly published root can carry scratch state
                // forward. A reopen failure after the durable write is not a rejection.
                let repinned = (|| -> PactResult<PinnedFile> {
                    let next = pin(&self.path, Arc::clone(&self.counters), &self.options)?;
                    state.verify_pinned(&next.snapshot)?;
                    let metadata = next.snapshot.metadata()?;
                    crate::pact_file::append_state::check_metadata_eligibility(
                        &metadata,
                        &self.branch_id,
                    )?;
                    if next.platform_id != published.platform_id
                        || next.snapshot.transaction_root() != published.transaction_address
                        || metadata.head_revisions.get(&self.branch_id) != Some(&revision)
                        || metadata.head_transaction_ids.get(&self.branch_id)
                            != Some(&prepared.transaction_id)
                    {
                        return Err(PactError::invalid(
                            "published neutral head changed before repin",
                        ));
                    }
                    Ok(next)
                })();
                self.pinned = repinned.map_err(|error| {
                    self.reconciliation_required = true;
                    PactAppendFailure::OutcomeUnknown {
                        source: batch.source.clone(),
                        batch_id: batch.batch_id.clone(),
                        cause: std::io::Error::other(error.to_string()),
                    }
                })?;
                self.version.generation = published.generation;
                self.version.revision = revision;
                if let Some(full) = self.state.as_mut() {
                    // No message, lifecycle or topology mutations occurred.
                    full.advance(
                        revision,
                        published.generation,
                        published.committed_len,
                        published.index_root_address,
                    );
                }
                let receipt = self
                    .read_published_neutral_receipt(&batch.source, &batch.batch_id)
                    .and_then(|receipt| {
                        if receipt.version == self.version
                            && receipt.request_digest == digest
                            && receipt.transaction_id == prepared.transaction_id
                        {
                            Ok(receipt)
                        } else {
                            Err(PactAppendFailure::Corrupt(
                                "receipt does not describe the published extension batch".into(),
                            ))
                        }
                    })
                    .map_err(|error| {
                        self.reconciliation_required = true;
                        PactAppendFailure::OutcomeUnknown {
                            source: batch.source.clone(),
                            batch_id: batch.batch_id.clone(),
                            cause: std::io::Error::other(error.to_string()),
                        }
                    })?;
                self.maintain_after_commit();
                Ok(PactAppendOutcome::Committed(receipt))
            }
            Err(PublishError::Rejected(error)) => Err(self.map_rejected(error)),
            Err(PublishError::Unknown(cause)) => {
                self.reconciliation_required = true;
                Err(PactAppendFailure::OutcomeUnknown {
                    source: batch.source,
                    batch_id: batch.batch_id,
                    cause,
                })
            }
        }
    }

    fn read_published_neutral_receipt(
        &self,
        source: &str,
        batch_id: &str,
    ) -> Result<PactAppendReceipt, PactAppendFailure> {
        #[cfg(test)]
        if self.fault == Some(FaultPoint::BeforeNeutralReceiptRead) {
            return Err(PactAppendFailure::RejectedIo(std::io::Error::other(
                "injected receipt read failure",
            )));
        }
        self.lookup(source, batch_id)?.ok_or_else(|| {
            PactAppendFailure::Corrupt("committed extension batch has no readable receipt".into())
        })
    }
}
