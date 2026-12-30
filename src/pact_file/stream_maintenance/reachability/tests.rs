use std::collections::HashSet;
use std::sync::Arc;

use super::*;
use crate::pact_file::backend::IoCounterSet;
use crate::pact_file::btree::PAGE_BYTES;
use crate::pact_file::codec::{self, MAX_INDEX_BATCH_PAGES};
use crate::pact_file::layout::HEADER_BYTES;
use crate::pact_file::snapshot::Snapshot;

fn oracle(snapshot: &Snapshot, roots: &[u64]) -> u64 {
    let mut visited = HashSet::new();
    let mut pending = roots.to_vec();
    while let Some(address) = pending.pop() {
        if visited.insert(address) {
            pending.extend(page_references(&snapshot.read_page(address).unwrap()).unwrap());
        }
    }
    visited.len() as u64
}

#[test]
fn bounded_bitmap_uses_no_visited_scratch_for_native_fixture() {
    let temp = tempfile::tempdir().unwrap();
    let path = super::super::tests::recorded_fixture(temp.path(), 4);
    let before = super::super::tests::observe(&path, 4);
    let snapshot = Snapshot::open(&path, Arc::new(IoCounterSet::default())).unwrap();
    let options = PactMemoryOptions::default();
    let roots = [snapshot.index_root(), snapshot.index_root()];
    let expected = oracle(&snapshot, &roots);
    let catalog = catalog(snapshot.mapping(), options.scratch_cache_bytes);
    let report = count_reachable_pages_cancelable(
        &snapshot,
        snapshot.mapping(),
        roots.into_iter().map(Ok),
        catalog,
        &options,
        None,
    )
    .unwrap();
    assert_eq!(report.pages, expected);
    assert_eq!(super::super::tests::observe(&path, 4), before);
    eprintln!("native fixture resources: {report:?}");
    assert_eq!(
        report.scratch_pages_written, 0,
        "admitted bitmap must not write a visited tree"
    );
    assert_eq!(
        report.scratch_bytes, 0,
        "admitted bitmap must not create scratch"
    );
    assert!(report.workspace_peak_bytes <= options.scratch_cache_bytes);
}

fn catalog(mapping: &[u8], budget: usize) -> BatchCatalog {
    let mut catalog = BatchCatalog::new(budget);
    let mut position = HEADER_BYTES;
    while position < mapping.len() {
        let offset = position as u64;
        let record = codec::read_record(mapping, &mut position).unwrap();
        if record.kind == codec::RecordKind::IndexPage {
            catalog
                .add_batch(
                    offset,
                    codec::index_page_batch_page_count(record.payload).unwrap(),
                )
                .unwrap();
        }
    }
    catalog
}

fn overflow(next: Option<u64>) -> [u8; PAGE_BYTES] {
    let mut page = [0; PAGE_BYTES];
    page[..4].copy_from_slice(b"PBT2");
    page[4] = 2;
    page[5] = 3;
    page[8..10].copy_from_slice(&8_u16.to_le_bytes());
    page[64..72].copy_from_slice(&next.unwrap_or_default().to_le_bytes());
    let mut hash = blake3::Hasher::new();
    hash.update(&page[..16]);
    hash.update(&page[64..72]);
    page[16..20].copy_from_slice(&hash.finalize().as_bytes()[..4]);
    page
}

struct EncodedPages(Vec<u8>);

impl PageReader for EncodedPages {
    fn read_page(&self, address: u64) -> PactResult<[u8; PAGE_BYTES]> {
        codec::decode_index_page_record(&self.0, address)
    }
}

fn encoded(pages: &[[u8; PAGE_BYTES]]) -> EncodedPages {
    let mut bytes = vec![0; HEADER_BYTES];
    bytes.extend(codec::encode_index_page_batch_record(1, pages).unwrap());
    EncodedPages(bytes)
}

fn address(ordinal: usize) -> u64 {
    codec::pack_index_page_address(HEADER_BYTES as u64, ordinal).unwrap()
}

fn run_encoded(
    pages: &EncodedPages,
    roots: &[u64],
    budget: usize,
) -> PactResult<ReachabilityReport> {
    let options = PactMemoryOptions {
        scratch_cache_bytes: budget,
        io_chunk_bytes: 769,
        ..PactMemoryOptions::default()
    };
    count_reachable_pages_cancelable(
        pages,
        &pages.0,
        roots.iter().copied().map(Ok),
        catalog(&pages.0, budget),
        &options,
        None,
    )
}

#[test]
fn budgets_zero_tiny_exact_fit_and_one_byte_short_use_exact_paths() {
    let pages = encoded(&[overflow(None)]);
    let required = workspace_bytes(1, 1).unwrap();
    for budget in [0, 1, required - 1, required, required + 1, 8 * 1024 * 1024] {
        let report = run_encoded(&pages, &[address(0), address(0)], budget).unwrap();
        assert_eq!(report.pages, 1);
        assert_eq!(report.enqueued_pages, 1);
        assert!(
            report.workspace_peak_bytes <= budget,
            "{budget}: {report:?}"
        );
        assert_eq!(
            report.scratch_bytes == 0,
            budget >= required,
            "{budget}: {report:?}"
        );
    }
}

#[test]
fn sparse_offsets_and_full_fifteen_bit_ordinals_have_dense_storage() {
    let sparse = (1_u64 << 48) + 71;
    let mut catalog = BatchCatalog::new(1024 * 1024);
    catalog.add_batch(HEADER_BYTES as u64, 1).unwrap();
    catalog.add_batch(sparse, MAX_INDEX_BATCH_PAGES).unwrap();
    let mut dense = catalog.into_dense().unwrap();
    for ordinal in [0, 1023, 1024, 32767] {
        let address = codec::pack_index_page_address(sparse, ordinal).unwrap();
        assert!(dense.enqueue(address).unwrap());
        assert!(!dense.enqueue(address).unwrap());
    }
    assert_eq!(dense.bits.len(), (MAX_INDEX_BATCH_PAGES + 1).div_ceil(8));
    assert!(dense.workspace_bytes() < 300_000);
    assert!(
        dense
            .enqueue(codec::pack_index_page_address(sparse - 1, 0).unwrap())
            .is_err()
    );
    assert!(
        dense
            .enqueue(codec::pack_index_page_address(HEADER_BYTES as u64, 1).unwrap())
            .is_err()
    );
}

#[test]
fn arithmetic_and_allocation_admission_are_checked() {
    assert!(workspace_bytes(usize::MAX, 1).is_none());
    assert!(workspace_bytes(1, usize::MAX).is_none());
    assert!(try_capacity::<u64>(usize::MAX).is_none());
    let mut catalog = BatchCatalog::new(usize::MAX);
    assert!(catalog.add_batch(1_u64 << 49, 1).is_err());
    assert!(catalog.add_batch(1, 0).is_err());
    assert!(catalog.add_batch(1, MAX_INDEX_BATCH_PAGES + 1).is_err());
    catalog.add_batch(1, 1).unwrap();
    assert!(catalog.add_batch(1, 1).is_err());
    catalog.pages = u64::MAX;
    assert!(catalog.add_batch(2, 1).is_err());
}

#[test]
fn duplicate_shared_roots_and_cycles_enqueue_each_page_once() {
    let pages = encoded(&[
        overflow(Some(address(1))),
        overflow(Some(address(2))),
        overflow(Some(address(1))),
        overflow(Some(address(2))),
    ]);
    for budget in [0, 1, 4096] {
        let report = run_encoded(
            &pages,
            &[address(0), address(3), address(0), address(2)],
            budget,
        )
        .unwrap();
        assert_eq!(report.pages, 4);
        assert_eq!(report.enqueued_pages, 4);
        assert!(report.pending_peak <= 4);
        assert!(report.workspace_peak_bytes <= budget);
    }
}

#[test]
fn invalid_start_ordinal_and_page_checksum_propagate_on_both_paths() {
    for budget in [0, 4096] {
        let pages = encoded(&[overflow(None)]);
        for root in [
            address(1),
            codec::pack_index_page_address((HEADER_BYTES + 1) as u64, 0).unwrap(),
        ] {
            assert_eq!(
                run_encoded(&pages, &[root], budget).unwrap_err().kind(),
                crate::PactErrorKind::CorruptFile
            );
        }
        let mut page = overflow(None);
        page[16] ^= 1;
        let pages = encoded(&[page]);
        let error = run_encoded(&pages, &[address(0)], budget).unwrap_err();
        assert_eq!(error.kind(), crate::PactErrorKind::CorruptFile);
        assert!(error.to_string().contains("checksum"));
    }
}

#[test]
fn accepted_batch_ordinals_above_writer_target_are_read_and_validated() {
    let mut pages = vec![overflow(None); MAX_INDEX_BATCH_PAGES];
    pages[1024] = overflow(Some(address(32767)));
    let pages = encoded(&pages);
    for budget in [0, 1024 * 1024] {
        let report = run_encoded(&pages, &[address(1024), address(32767)], budget).unwrap();
        assert_eq!(report.pages, 2);
    }
}

#[test]
fn low_budget_and_bitmap_assessments_make_identical_maintenance_decisions() {
    let temp = tempfile::tempdir().unwrap();
    let path = super::super::tests::recorded_fixture(temp.path(), 8);
    let snapshot = Snapshot::open(&path, Arc::new(IoCounterSet::default())).unwrap();
    let policy = super::super::MaintenancePolicy::default();
    let expected =
        super::super::assess_cancelable(&snapshot, &PactMemoryOptions::default(), &policy, None)
            .unwrap();
    for budget in [0, 1, 64] {
        let options = PactMemoryOptions {
            scratch_cache_bytes: budget,
            ..PactMemoryOptions::default()
        };
        assert_eq!(
            super::super::assess_cancelable(&snapshot, &options, &policy, None).unwrap(),
            expected
        );
    }
}

#[test]
fn nested_valid_index_record_is_not_a_physical_batch_start() {
    let nested = codec::encode_index_page_batch_record(1, &[overflow(None)]).unwrap();
    let mut bytes = vec![0; HEADER_BYTES];
    codec::push_record_with_flags(&mut bytes, codec::RecordKind::ContentBody, 1, 0, &nested)
        .unwrap();
    let pages = EncodedPages(bytes);
    let forged =
        codec::pack_index_page_address((HEADER_BYTES + codec::RECORD_HEADER_BYTES) as u64, 0)
            .unwrap();
    // The ordinary page reader accepts this valid nested record. Physical membership must not.
    assert!(pages.read_page(forged).is_ok());
    for budget in [0, 4096] {
        let error = run_encoded(&pages, &[forged], budget).unwrap_err();
        assert_eq!(error.kind(), crate::PactErrorKind::CorruptFile);
        assert!(error.to_string().contains("physical index batch"));
    }
}

#[test]
fn baseline_roots_stream_with_current_root_and_share_one_visited_set() {
    let mut pages = encoded(&[
        overflow(Some(address(1))),
        overflow(None),
        overflow(Some(address(1))),
    ]);
    // Two minimal baseline descriptors and a compact region. This exercises actual record
    // framing/checksums and the same baseline discriminator used by production assessment.
    let mut baseline = vec![0; 10];
    baseline[9] = 3;
    for root in [address(0), address(2), address(0)] {
        codec::push_record_with_flags(
            &mut pages.0,
            codec::RecordKind::Transaction,
            1,
            0,
            &baseline,
        )
        .unwrap();
        codec::push_record_with_flags(
            &mut pages.0,
            codec::RecordKind::IndexDelta,
            1,
            0,
            &root.to_le_bytes(),
        )
        .unwrap();
    }
    codec::push_record_with_flags(
        &mut pages.0,
        codec::RecordKind::CompactTransaction,
        1,
        0,
        &[],
    )
    .unwrap();
    codec::push_record_with_flags(
        &mut pages.0,
        codec::RecordKind::IndexDelta,
        1,
        0,
        &u64::MAX.to_le_bytes(),
    )
    .unwrap();
    let roots = live_roots_cancelable(&pages.0, address(2), None)
        .collect::<PactResult<Vec<_>>>()
        .unwrap();
    assert_eq!(roots, [address(2), address(0), address(2), address(0)]);
    for budget in [0, 4096] {
        let options = PactMemoryOptions {
            scratch_cache_bytes: budget,
            ..PactMemoryOptions::default()
        };
        let report = count_reachable_pages_cancelable(
            &pages,
            &pages.0,
            live_roots_cancelable(&pages.0, address(2), None),
            catalog(&pages.0, budget),
            &options,
            None,
        )
        .unwrap();
        assert_eq!(report.pages, 3);
        assert_eq!(report.enqueued_pages, 3);
    }
}

#[test]
fn directory_admission_drops_state_then_still_rejects_corrupt_batches() {
    let mut catalog = BatchCatalog::new(1024);
    catalog.add_batch(100, 1).unwrap();
    assert!(catalog.batches.is_some());
    catalog.add_batch(200, MAX_INDEX_BATCH_PAGES).unwrap();
    assert!(catalog.batches.is_none());
    assert!(catalog.add_batch(201, 0).is_err());
    catalog.add_batch(202, 1).unwrap();
    assert!(catalog.into_dense().is_none());
}

#[test]
fn native_record_checksum_corruption_is_not_an_admission_failure() {
    let temp = tempfile::tempdir().unwrap();
    let path = super::super::tests::recorded_fixture(temp.path(), 2);
    let mut bytes = std::fs::read(&path).unwrap();
    let mut position = HEADER_BYTES;
    while position < bytes.len() {
        let offset = position;
        let record = codec::read_record(&bytes, &mut position).unwrap();
        if record.kind == codec::RecordKind::IndexPage {
            bytes[offset + codec::RECORD_HEADER_BYTES] ^= 1;
            break;
        }
    }
    std::fs::write(&path, bytes).unwrap();
    let snapshot = Snapshot::open(&path, Arc::new(IoCounterSet::default())).unwrap();
    for budget in [0, 8 * 1024 * 1024] {
        let options = PactMemoryOptions {
            scratch_cache_bytes: budget,
            ..PactMemoryOptions::default()
        };
        let error = super::super::assess_cancelable(
            &snapshot,
            &options,
            &super::super::MaintenancePolicy::default(),
            None,
        )
        .unwrap_err();
        assert_eq!(error.kind(), crate::PactErrorKind::CorruptFile);
        assert!(error.to_string().contains("checksum"));
    }
}

#[test]
fn fallback_large_frontier_and_unaligned_pages_roundtrip_and_cleanup() {
    let pages = encoded(&vec![overflow(None); 512]);
    let options = PactMemoryOptions {
        scratch_cache_bytes: 0,
        io_chunk_bytes: 769,
        ..PactMemoryOptions::default()
    };
    let mut state = DiskVisited::new(&pages.0, &options, None).unwrap();
    let path = state.scratch.spool().path().unwrap().to_path_buf();
    for ordinal in 0..512 {
        assert!(state.enqueue(address(ordinal)).unwrap());
    }
    assert_eq!(state.pending, 512);
    assert_eq!(state.scratch.cache_resident_bytes(), 0);
    assert!(
        !state
            .visited
            .root_address()
            .unwrap()
            .is_multiple_of(PAGE_BYTES as u64)
    );
    let bytes = state.scratch.scratch_bytes();
    assert_eq!(
        bytes,
        (state.scratch.pages_written() + 1) * PAGE_BYTES as u64 + 512 * 16
    );
    for ordinal in (0..512).rev() {
        assert_eq!(state.pop().unwrap(), Some(address(ordinal)));
        assert!(!state.enqueue(address(ordinal)).unwrap());
    }
    assert_eq!(state.pop().unwrap(), None);
    assert_eq!(state.pending, 0);
    assert_eq!(state.scratch.scratch_bytes(), bytes);
    drop(state);
    assert!(!path.exists());
}

struct FailingSpool {
    bytes: Vec<u8>,
    capacity: usize,
    fail_reads: bool,
}

impl crate::pact_file::scratch::ScratchBackend for FailingSpool {
    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if self.bytes.len() + bytes.len() > self.capacity {
            return Err(std::io::Error::from_raw_os_error(28));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn read_at(&self, bytes: &mut [u8], offset: u64) -> std::io::Result<()> {
        if self.fail_reads {
            return Err(std::io::Error::other("injected scratch read failure"));
        }
        bytes.copy_from_slice(&self.bytes[offset as usize..offset as usize + bytes.len()]);
        Ok(())
    }
}

fn inject_spool(state: &mut DiskVisited, extra: usize, fail_reads: bool) {
    use crate::pact_file::scratch::ScratchFile;
    let bytes = state
        .scratch
        .spool()
        .read_span(SpoolSpan {
            offset: 0,
            len: state.scratch.scratch_bytes(),
        })
        .unwrap();
    let capacity = bytes.len() + extra;
    let mut spool = ScratchFile::with_backend(
        Box::new(FailingSpool {
            bytes: Vec::new(),
            capacity,
            fail_reads,
        }),
        1,
    );
    spool.append(&bytes).unwrap();
    *state.scratch.spool_mut() = spool;
}

#[test]
fn fallback_pending_write_and_read_errors_propagate() {
    let pages = encoded(&[overflow(None)]);
    let options = PactMemoryOptions {
        scratch_cache_bytes: 0,
        ..PactMemoryOptions::default()
    };
    let mut state = DiskVisited::new(&pages.0, &options, None).unwrap();
    // Permit the real visited leaf write, then fail the following 16-byte pending node.
    inject_spool(&mut state, PAGE_BYTES, false);
    let before = state.scratch.scratch_bytes();
    let error = state.enqueue(address(0)).unwrap_err();
    assert_eq!(error.kind(), crate::PactErrorKind::Io);
    assert_eq!(state.scratch.scratch_bytes(), before + PAGE_BYTES as u64);
    assert_eq!(state.pending, 0);
    assert_eq!(state.top, None);

    let mut state = DiskVisited::new(&pages.0, &options, None).unwrap();
    state.enqueue(address(0)).unwrap();
    inject_spool(&mut state, 0, true);
    assert_eq!(state.pop().unwrap_err().kind(), crate::PactErrorKind::Io);
    assert_eq!(state.pending, 1);
}

// TMPDIR selects the temporary directory on Unix; this is a Unix-specific resource control.
#[cfg(unix)]
#[test]
fn fast_path_needs_no_temp_directory_but_fallback_requires_scratch() {
    let temp = tempfile::tempdir().unwrap();
    let path = super::super::tests::recorded_fixture(temp.path(), 2);
    let missing = temp.path().join("absent-temp-directory");
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pact_file::stream_maintenance::reachability::tests::no_temporary_directory_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("PACT_BITMAP_TEST_FIXTURE", &path)
        .env("TMPDIR", &missing)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!missing.exists());
    let scratch_dir = temp.path().join("writable-scratch");
    std::fs::create_dir(&scratch_dir).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pact_file::stream_maintenance::reachability::tests::no_temporary_directory_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("PACT_BITMAP_TEST_FIXTURE", &path)
        .env("PACT_BITMAP_TEST_TMP_WRITABLE", "1")
        .env("TMPDIR", &scratch_dir)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(std::fs::read_dir(scratch_dir).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
#[ignore = "child-only Unix resource control, launched with an isolated TMPDIR"]
fn no_temporary_directory_child() {
    let path = std::path::PathBuf::from(
        std::env::var_os("PACT_BITMAP_TEST_FIXTURE").expect("child fixture"),
    );
    let snapshot = Snapshot::open(&path, Arc::new(IoCounterSet::default())).unwrap();
    let options = PactMemoryOptions::default();
    let roots = live_roots_cancelable(snapshot.mapping(), snapshot.index_root(), None)
        .collect::<PactResult<Vec<_>>>()
        .unwrap();
    let expected = oracle(&snapshot, &roots);
    let report = count_reachable_pages_cancelable(
        &snapshot,
        snapshot.mapping(),
        roots.iter().copied().map(Ok),
        catalog(snapshot.mapping(), options.scratch_cache_bytes),
        &options,
        None,
    )
    .unwrap();
    assert_eq!(report.pages, expected);
    assert_eq!(report.scratch_bytes, 0);
    let options = PactMemoryOptions {
        scratch_cache_bytes: 0,
        ..options
    };
    let fallback = count_reachable_pages_cancelable(
        &snapshot,
        snapshot.mapping(),
        roots.iter().copied().map(Ok),
        catalog(snapshot.mapping(), 0),
        &options,
        None,
    );
    if std::env::var_os("PACT_BITMAP_TEST_TMP_WRITABLE").is_some() {
        let fallback = fallback.unwrap();
        assert_eq!(fallback.pages, expected);
        assert!(fallback.scratch_bytes > 0);
        let mut page = overflow(None);
        page[16] ^= 1;
        assert_eq!(
            run_encoded(&encoded(&[page]), &[address(0)], 0)
                .unwrap_err()
                .kind(),
            crate::PactErrorKind::CorruptFile
        );
        // The parent checks this isolated temporary directory is empty after both success
        // and the page-checksum error propagated through the real traversal.
    } else {
        assert_eq!(fallback.unwrap_err().kind(), crate::PactErrorKind::Io);
    }
}
