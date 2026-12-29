use super::*;

fn dummy_key(name: &str, collect_records: bool) -> ScanCacheKey {
    ScanCacheKey {
        path: PathBuf::from(name),
        file_len: 1024,
        modified_nanos: 1,
        collect_records,
    }
}

fn dummy_scanned(payload_bytes: usize, file_bytes: usize) -> Arc<ScannedFile> {
    let records = if payload_bytes == 0 {
        Vec::new()
    } else {
        vec![ScannedRecord {
            kind: "ledger".to_string(),
            payload: Value::Null,
            payload_bytes,
            sequence: 1,
        }]
    };
    Arc::new(ScannedFile {
        manifest: PactFileManifest {
            file_bytes,
            ..PactFileManifest::default()
        },
        records,
        errors: Vec::new(),
    })
}

#[test]
fn scan_cache_skips_oversized_full_ledger_entries_and_enforces_byte_budget() {
    let mut cache = ScanCache::default();

    // Oversized collect_records entry (> SCAN_CACHE_MAX_ENTRY_BYTES) must never be pinned.
    let huge = dummy_scanned(600 * 1024, 5 * 1024 * 1024);
    let huge_est = estimate_scanned_retained_bytes(&huge, true);
    assert!(huge_est > SCAN_CACHE_MAX_ENTRY_BYTES);
    cache.insert_bounded(
        dummy_key("/tmp/huge.pact", true),
        Arc::clone(&huge),
        huge_est,
    );
    assert_eq!(cache.entries.len(), 0);
    assert_eq!(cache.total_bytes, 0);
    assert_eq!(Arc::strong_count(&huge), 1, "caller owns the only Arc");

    // Manifest-only scan of the same large file stays small and caches cleanly.
    let summary = dummy_scanned(0, 50 * 1024 * 1024);
    let summary_est = estimate_scanned_retained_bytes(&summary, false);
    assert!(summary_est < 16 * 1024);
    let k_summary = dummy_key("/tmp/huge.pact", false);
    cache.insert_bounded(k_summary.clone(), Arc::clone(&summary), summary_est);
    assert!(cache.get_lru(&k_summary).is_some());

    // Inserting 10 entries of 1.5 MiB each must evict LRU entries so total_bytes <= 8 MiB.
    for i in 0..10 {
        let entry_bytes = 1536 * 1024;
        let key = dummy_key(&format!("/tmp/f{i}.pact"), true);
        cache.insert_bounded(key, dummy_scanned(0, 1024), entry_bytes);
        assert!(
            cache.total_bytes <= SCAN_CACHE_MAX_TOTAL_BYTES,
            "total_bytes {} exceeded budget {}",
            cache.total_bytes,
            SCAN_CACHE_MAX_TOTAL_BYTES
        );
        assert!(cache.entries.len() <= SCAN_CACHE_MAX_ENTRIES);
    }
    assert!(cache.entries.len() <= 5);

    // Touch the oldest remaining entry to verify LRU promotion before inserting another.
    let oldest_key = cache.entries[0].key.clone();
    let second_key = cache.entries[1].key.clone();
    assert!(cache.get_lru(&oldest_key).is_some());
    cache.insert_bounded(
        dummy_key("/tmp/new.pact", true),
        dummy_scanned(0, 1024),
        1536 * 1024,
    );
    assert!(
        cache.entries.iter().any(|e| e.key == oldest_key),
        "recently used entry should survive LRU eviction"
    );
    assert!(
        !cache.entries.iter().any(|e| e.key == second_key),
        "least recently used entry should be evicted"
    );

    // Clear evicts all retained bytes.
    cache.clear();
    assert_eq!(cache.entries.len(), 0);
    assert_eq!(cache.total_bytes, 0);
}
