//! Opt-in diagnosis of assessment, not a production optimization or a timing assertion.
//! PACT_MAINTENANCE_PROBE_SEED_BATCHES=1|5 (default 1); each batch has 16 x 500,000
//! ASCII payload bytes, followed by one tiny append. PACT_MAINTENANCE_PROBE_RAM_VISITED=1
//! additionally runs an unbounded-memory traversal oracle, never a production candidate.
//! Run alone: cargo test --lib execution_probe -- --ignored --nocapture --test-threads=1

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use serde_json::json;

use super::super::reachability::count_reachable_pages_cancelable;
use super::super::{BatchCatalog, transaction_record_is_baseline};
use crate::error::{PactError, PactResult};
use crate::pact_file::backend::{IoCounterSet, reset_storage_counters, storage_counters};
use crate::pact_file::btree::{PageReader, page_references};
use crate::pact_file::codec::{self, RecordKind, read_record};
use crate::pact_file::layout::HEADER_BYTES;
use crate::pact_file::snapshot::Snapshot;
use crate::{PactAppendExtensionBatch, PactAppendWriter, PactExtensionRecord, PactMemoryOptions};

const SOURCE: &str = "diagnostic";
const PAYLOAD_BYTES: usize = 500_000;
const RECORDS_PER_BATCH: usize = 16;

fn payload() -> String {
    // SplitMix64 seed 0; concatenate little-endian output words, take 250,000 bytes,
    // lowercase hex. Reuse this payload for every large record. Not Python MT19937.
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut state = 0_u64;
    let mut text = String::with_capacity(PAYLOAD_BYTES);
    while text.len() < PAYLOAD_BYTES {
        state = state.wrapping_add(0x9e3779b97f4a7c15);
        let mut word = state;
        word = (word ^ (word >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        word = (word ^ (word >> 27)).wrapping_mul(0x94d049bb133111eb);
        word ^= word >> 31;
        for byte in word.to_le_bytes() {
            if text.len() == PAYLOAD_BYTES {
                break;
            }
            text.push(HEX[usize::from(byte >> 4)] as char);
            text.push(HEX[usize::from(byte & 15)] as char);
        }
    }
    text
}

fn record(id: String, text: &str) -> PactExtensionRecord {
    let mut record = PactExtensionRecord::new(
        "diagnostic.v1",
        "diagnostic.v1",
        id,
        json!({ "text": text }),
    );
    record.index_keys = vec![SOURCE.to_string()];
    record
}

fn append(writer: &mut PactAppendWriter, batch_id: &str, records: Vec<PactExtensionRecord>) {
    let expected_ids = records
        .iter()
        .map(|record| record.record_id.clone())
        .collect::<Vec<_>>();
    writer
        .append_extensions(PactAppendExtensionBatch {
            source: SOURCE.to_string(),
            batch_id: batch_id.to_string(),
            expected: writer.version().clone(),
            previous_checkpoint: writer.checkpoint(SOURCE).expect("previous checkpoint"),
            checkpoint: Some(batch_id.to_string()),
            records,
        })
        .expect("neutral append with normal validation");
    assert_eq!(
        writer
            .lookup(SOURCE, batch_id)
            .expect("receipt lookup")
            .expect("receipt")
            .row_ids,
        expected_ids,
    );
    assert!(writer.last_maintenance().is_none());
}

fn snapshot(path: &Path, options: &PactMemoryOptions) -> Snapshot {
    Snapshot::open_with_memory_options(path, Arc::new(IoCounterSet::default()), options)
        .expect("fresh snapshot with empty decoded-page cache")
}

fn timed<T>(stage: &str, operation: impl FnOnce() -> PactResult<T>) -> T {
    // Run with --test-threads=1: counters are process-wide. Direct codec/mmap scans
    // are not counted, so zero counters there do not mean zero bytes examined.
    reset_storage_counters();
    eprintln!("execution_probe stage={stage} starting");
    let start = Instant::now();
    let result = operation().expect("assessment stage");
    let wall = start.elapsed().as_secs_f64();
    let counters = storage_counters();
    eprintln!(
        "execution_probe stage={stage} wall_seconds={wall:.6} cpu_seconds=unavailable counters={counters:?}"
    );
    assert_eq!(counters.operations_replayed, 0);
    assert_eq!(counters.ledger_hydrations, 0);
    result
}

// Baseline record-gathering loop plus the approved bitmap directory collection. Directory
// admission is timed HERE, outside traversal, matching production assessment's boundary.
// Keep read_record and index_page_batch_page_count validation intact.
fn gather_assessment_roots(
    snapshot: &Snapshot,
    options: &PactMemoryOptions,
) -> PactResult<(u64, BTreeSet<u64>, Vec<u64>, BatchCatalog)> {
    let mapping = snapshot.mapping();
    let committed = usize::try_from(snapshot.committed_len())
        .map_err(|_| PactError::corrupt("Pact committed length exceeds platform limits"))?;
    let mut index_pages = 0_u64;
    let mut catalog = BatchCatalog::new(options.scratch_cache_bytes);
    let mut hot_segments = std::collections::BTreeSet::new();
    let mut live_roots = vec![snapshot.index_root()];
    let mut region_is_baseline = false;
    let mut position = HEADER_BYTES;
    while position < committed {
        let offset = position as u64;
        let record = read_record(&mapping[..committed], &mut position)?;
        match record.kind {
            RecordKind::Transaction => {
                region_is_baseline = transaction_record_is_baseline(record.payload);
            }
            RecordKind::CompactTransaction => region_is_baseline = false,
            RecordKind::IndexPage => {
                let count = codec::index_page_batch_page_count(record.payload)?;
                catalog.add_batch(offset, count)?;
                index_pages += count as u64;
                hot_segments.insert(record.generation);
            }
            RecordKind::IndexDelta => {
                if region_is_baseline && record.payload.len() == 8 {
                    let mut raw = [0_u8; 8];
                    raw.copy_from_slice(record.payload);
                    let root = u64::from_le_bytes(raw);
                    if root != snapshot.index_root() {
                        live_roots.push(root);
                    }
                }
            }
            _ => {}
        }
    }
    Ok((index_pages, hot_segments, live_roots, catalog))
}

// Deliberately unbounded-memory TEST ORACLE, not a proposed production replacement.
// Page reads/reference decoding retain production validation; only visited storage differs.
fn ram_visited_oracle(snapshot: &Snapshot, roots: &[u64]) -> PactResult<(u64, u64, usize)> {
    let mut visited = HashSet::<u64>::new();
    let mut stack = roots.to_vec();
    let mut references = 0_u64;
    while let Some(address) = stack.pop() {
        if !visited.insert(address) {
            continue;
        }
        let page = snapshot.read_page(address)?;
        for reference in page_references(&page)? {
            references += 1;
            if !visited.contains(&reference) {
                stack.push(reference);
            }
        }
    }
    Ok((visited.len() as u64, references, visited.capacity()))
}

#[test]
#[ignore = "large synthetic assessment-stage diagnostic; run explicitly and single-threaded"]
fn execution_probe() {
    let batches = match std::env::var("PACT_MAINTENANCE_PROBE_SEED_BATCHES").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("1") => 1,
        Ok("5") => 5,
        _ => panic!("PACT_MAINTENANCE_PROBE_SEED_BATCHES must be 1 or 5"),
    };
    let ram_oracle = match std::env::var("PACT_MAINTENANCE_PROBE_RAM_VISITED").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("0") => false,
        Ok("1") => true,
        _ => panic!("PACT_MAINTENANCE_PROBE_RAM_VISITED must be 0 or 1"),
    };
    let options = PactMemoryOptions::default();
    let payload = payload();
    assert_eq!(payload.len(), PAYLOAD_BYTES);
    assert!(payload.is_ascii());
    eprintln!(
        "execution_probe fixture seed_batches={batches} records_per_batch={RECORDS_PER_BATCH} payload_bytes={PAYLOAD_BYTES} large_payload_total_bytes={} tiny_records=1 payload_recipe=splitmix64_seed0_le_bytes_hex payload_blake3={} options={options:?} debug_assertions={} direct_mmap_scan_counters=unavailable",
        batches * RECORDS_PER_BATCH * PAYLOAD_BYTES,
        blake3::hash(payload.as_bytes()),
        cfg!(debug_assertions),
    );
    let temp = tempfile::tempdir().expect("new temporary target only");
    let path = temp.path().join("execution-probe.pact");
    assert!(!path.exists());
    let mut writer = PactAppendWriter::open_with_deterministic_authoring(
        &path,
        "main",
        options.clone(),
        super::options("probe_"),
    )
    .expect("create writer");
    writer.set_automatic_maintenance(false);
    let initial_version = writer.version().clone();
    for batch in 0..batches {
        append(
            &mut writer,
            &format!("seed{batch}"),
            (0..RECORDS_PER_BATCH)
                .map(|row| record(format!("b{batch}r{row}"), &payload))
                .collect(),
        );
        eprintln!("execution_probe seeded_batch={}", batch + 1);
    }
    append(
        &mut writer,
        "tiny1",
        vec![record("tiny1".to_string(), "tiny")],
    );
    let version_before = writer.version().clone();
    let receipt_before = writer.latest_receipt(SOURCE).expect("latest receipt");
    assert_eq!(
        version_before.generation,
        initial_version.generation + batches as u64 + 1
    );
    assert_eq!(
        version_before.revision,
        initial_version.revision + batches as u64 + 1
    );

    let scan = snapshot(&path, &options);
    let file_len_before = std::fs::metadata(&path).expect("file metadata").len();
    assert_eq!(scan.committed_len(), file_len_before);
    // Hashing outside timing warms mapped bytes, but never the decoded index-page cache.
    // A byte-identical committed file proves preservation of all payloads, not just a sample.
    let file_hash_before = blake3::hash(scan.mapping());
    let metrics = timed("codec_measure_record_layout", || {
        codec::measure_record_layout(scan.mapping())
    });
    assert_eq!(metrics.file_bytes, file_len_before);
    assert_eq!(metrics.accounted_bytes(), file_len_before);
    let (index_pages, hot_segments, live_roots, catalog) =
        timed("assess_record_gather_loop", || {
            gather_assessment_roots(&scan, &options)
        });
    assert!(index_pages > 0);
    assert_eq!(hot_segments.len(), batches + 2); // Genesis, seeds, tiny append.
    eprintln!(
        "execution_probe layout={metrics:?} index_pages={index_pages} hot_segments={} live_roots={live_roots:?}",
        hot_segments.len()
    );

    let production = snapshot(&path, &options);
    let resources = timed("count_reachable_pages_budgeted_visited", || {
        count_reachable_pages_cancelable(
            &production,
            production.mapping(),
            live_roots.iter().copied().map(Ok),
            catalog,
            &options,
            None,
        )
    });
    eprintln!("execution_probe reachability_resources={resources:?}");
    let reachable = resources.pages;
    assert!(reachable > 0 && reachable <= index_pages);
    eprintln!(
        "execution_probe reachable_unique_pages={reachable} dead_pages={}",
        index_pages - reachable
    );
    drop(production);
    // Unlike the traversal-only stage above, production streams baseline roots in an extra
    // record pass. Measure the complete assessment separately; no baseline full-assess
    // timing was collected, so this stage is not a like-for-like historical speed ratio.
    let full_snapshot = snapshot(&path, &options);
    let full = timed("assess_full_budgeted_visited", || {
        super::super::assess_cancelable(
            &full_snapshot,
            &options,
            &super::super::MaintenancePolicy::default(),
            None,
        )
    });
    assert_eq!(full.index_pages, index_pages);
    assert_eq!(full.reachable_index_pages, reachable);
    assert_eq!(full.hot_segments, hot_segments.len() as u64);
    assert_eq!(
        full.dead_page_permille,
        (index_pages - reachable) * 1000 / index_pages
    );
    drop(full_snapshot);
    if ram_oracle {
        let oracle = snapshot(&path, &options);
        let (unique, references, capacity) = timed("unbounded_ram_visited_test_oracle", || {
            ram_visited_oracle(&oracle, &live_roots)
        });
        assert_eq!(unique, reachable);
        eprintln!(
            "execution_probe oracle_unique_pages={unique} oracle_reference_visits={references} oracle_set_capacity={capacity} oracle_key_capacity_bytes_lower_bound={}",
            capacity * std::mem::size_of::<u64>()
        );
    }

    let after = snapshot(&path, &options);
    assert_eq!(after.generation(), scan.generation());
    assert_eq!(after.index_root(), scan.index_root());
    assert_eq!(after.committed_len(), scan.committed_len());
    assert_eq!(
        std::fs::metadata(&path).expect("file metadata").len(),
        file_len_before
    );
    assert_eq!(blake3::hash(after.mapping()), file_hash_before);
    writer.close();
    let reopened = PactAppendWriter::open(&path, "main", options).expect("reopen writer");
    assert_eq!(reopened.version(), &version_before);
    assert_eq!(
        reopened.latest_receipt(SOURCE).expect("reopened receipt"),
        receipt_before
    );
    assert_eq!(
        reopened.checkpoint(SOURCE).expect("checkpoint"),
        Some("tiny1".to_string())
    );
    reopened.close();
    eprintln!(
        "execution_probe committed_bytes_payloads_version_receipt_checkpoint_unchanged=true file_blake3={file_hash_before}"
    );
}
