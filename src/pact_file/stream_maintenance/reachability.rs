//! Exact reachability with an admitted dense bitmap or a scratch-backed fallback.
//!
//! The bitmap, physical-batch directory and worst-case pending stack share the existing
//! scratch-cache budget. Only physical page counts size allocations, never packed addresses.
//! The fallback keeps both its exact COW tables and a linked pending stack in one disposable
//! spool. It retains the existing COW write amplification; it is not constant-cost in history.

use crate::error::{PactError, PactResult};
use crate::memory::PactMemoryOptions;
use crate::pact_file::btree::{CowBTree, PageReader, page_references};
use crate::pact_file::codec::{
    MAX_INDEX_BATCH_PAGES, RecordKind, index_page_batch_address, index_page_batch_page_count,
    index_page_ordinal, pack_index_page_address, read_record,
};
use crate::pact_file::layout::HEADER_BYTES;
use crate::pact_file::scratch::{ScratchPages, SpoolSpan};
use std::sync::atomic::AtomicBool;

#[cfg(test)]
mod tests;

#[derive(Debug, Default)]
pub(super) struct ReachabilityReport {
    pub(super) pages: u64,
    pub(super) enqueued_pages: u64,
    pub(super) scratch_pages_written: u64,
    pub(super) scratch_bytes: u64,
    /// Actual vector capacities or resident scratch-cache bytes, excluding existing bounded
    /// page-codec work and the scratch spool's existing I/O chunk buffers.
    pub(super) workspace_peak_bytes: usize,
    pub(super) pending_peak: usize,
}

#[derive(Clone, Copy)]
struct Batch {
    offset: u64,
    base: u64,
    count: usize,
}

/// Populated only by the validated, sequential physical-record scan. Once admission fails,
/// release the vector immediately; later corrupt records must still be checked by the scan.
pub(super) struct BatchCatalog {
    batches: Option<Vec<Batch>>,
    pages: u64,
    last_offset: Option<u64>,
    budget: usize,
    peak_bytes: usize,
}

fn workspace_bytes(batch_capacity: usize, pages: usize) -> Option<usize> {
    batch_capacity
        .checked_mul(std::mem::size_of::<Batch>())?
        .checked_add(pages.checked_add(7)?.checked_div(8)?)?
        .checked_add(pages.checked_mul(std::mem::size_of::<u64>())?)
}

fn try_capacity<T>(capacity: usize) -> Option<Vec<T>> {
    let mut values = Vec::new();
    values.try_reserve_exact(capacity).ok()?;
    Some(values)
}

impl BatchCatalog {
    pub(super) fn new(budget: usize) -> Self {
        Self {
            batches: Some(Vec::new()),
            pages: 0,
            last_offset: None,
            budget,
            peak_bytes: 0,
        }
    }

    pub(super) fn add_batch(&mut self, offset: u64, count: usize) -> PactResult<()> {
        if count == 0
            || count > MAX_INDEX_BATCH_PAGES
            || self.last_offset.is_some_and(|previous| previous >= offset)
            || pack_index_page_address(offset, count - 1).is_err()
        {
            return Err(PactError::corrupt("invalid Pact physical index batch"));
        }
        let base = self.pages;
        self.pages = base
            .checked_add(count as u64)
            .ok_or_else(|| PactError::corrupt("Pact physical page count overflow"))?;
        self.last_offset = Some(offset);
        if !self.admit_batch(Batch {
            offset,
            base,
            count,
        }) {
            self.batches = None;
        }
        Ok(())
    }

    fn admit_batch(&mut self, batch: Batch) -> bool {
        let Some(batches) = self.batches.as_mut() else {
            return false;
        };
        let Ok(pages) = usize::try_from(self.pages) else {
            return false;
        };
        if batches.len() == batches.capacity() {
            let Some(capacity) = batches.len().checked_add(1) else {
                return false;
            };
            let desired = capacity.max(batches.capacity().saturating_mul(2));
            let capacity =
                if workspace_bytes(desired, pages).is_some_and(|bytes| bytes <= self.budget) {
                    desired
                } else {
                    capacity
                };
            if workspace_bytes(capacity, pages).is_none_or(|bytes| bytes > self.budget) {
                return false;
            }
            // Separate buffers let us account for BOTH capacities while growing the directory.
            let Some(transient) = capacity
                .checked_add(batches.capacity())
                .and_then(|slots| slots.checked_mul(std::mem::size_of::<Batch>()))
            else {
                return false;
            };
            if transient > self.budget {
                return false;
            }
            let Some(mut replacement) = try_capacity::<Batch>(capacity) else {
                return false;
            };
            let Some(actual_transient) = replacement
                .capacity()
                .checked_add(batches.capacity())
                .and_then(|slots| slots.checked_mul(std::mem::size_of::<Batch>()))
            else {
                return false;
            };
            if actual_transient > self.budget
                || workspace_bytes(replacement.capacity(), pages)
                    .is_none_or(|bytes| bytes > self.budget)
            {
                return false;
            }
            self.peak_bytes = self.peak_bytes.max(actual_transient);
            replacement.extend_from_slice(batches);
            *batches = replacement;
        }
        if workspace_bytes(batches.capacity(), pages).is_none_or(|bytes| bytes > self.budget) {
            return false;
        }
        batches.push(batch);
        true
    }

    fn into_dense(self) -> Option<DenseVisited> {
        let batches = self.batches?;
        let pages = usize::try_from(self.pages).ok()?;
        if workspace_bytes(batches.capacity(), pages)? > self.budget {
            return None;
        }
        let bit_len = pages.checked_add(7)?.checked_div(8)?;
        let mut bits = try_capacity::<u8>(bit_len)?;
        let directory_bytes = batches
            .capacity()
            .checked_mul(std::mem::size_of::<Batch>())?;
        if directory_bytes.checked_add(bits.capacity())? > self.budget {
            return None;
        }
        let pending = try_capacity::<u64>(pages)?;
        let bytes = directory_bytes
            .checked_add(bits.capacity())?
            .checked_add(pending.capacity().checked_mul(std::mem::size_of::<u64>())?)?;
        if bytes > self.budget {
            return None;
        }
        bits.resize(bit_len, 0);
        Some(DenseVisited {
            batches,
            bits,
            pending,
        })
    }
}

struct DenseVisited {
    batches: Vec<Batch>,
    bits: Vec<u8>,
    pending: Vec<u64>,
}

impl DenseVisited {
    fn workspace_bytes(&self) -> usize {
        self.batches.capacity() * std::mem::size_of::<Batch>()
            + self.bits.capacity()
            + self.pending.capacity() * std::mem::size_of::<u64>()
    }

    fn enqueue(&mut self, address: u64) -> PactResult<bool> {
        let offset = index_page_batch_address(address);
        let index = self
            .batches
            .binary_search_by_key(&offset, |batch| batch.offset)
            .map_err(|_| {
                PactError::corrupt("Pact page does not reference a physical index batch")
            })?;
        let batch = &self.batches[index];
        let ordinal = index_page_ordinal(address);
        if ordinal >= batch.count {
            return Err(PactError::corrupt(
                "Pact index page ordinal is out of range",
            ));
        }
        let dense = batch
            .base
            .checked_add(ordinal as u64)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| PactError::corrupt("Pact dense page address overflow"))?;
        let byte = self
            .bits
            .get_mut(dense / 8)
            .ok_or_else(|| PactError::corrupt("Pact dense page address is out of range"))?;
        let mask = 1 << (dense % 8);
        if *byte & mask != 0 {
            return Ok(false);
        }
        // Mark on enqueue: even cycles/shared roots cannot exceed one slot per physical page.
        if self.pending.len() == self.pending.capacity() {
            return Err(PactError::internal(
                "Pact admitted pending capacity exhausted",
            ));
        }
        *byte |= mask;
        self.pending.push(address);
        Ok(true)
    }
}

struct DiskVisited {
    scratch: ScratchPages,
    batches: CowBTree,
    visited: CowBTree,
    top: Option<u64>,
    pending: usize,
}

impl DiskVisited {
    fn new(
        mapping: &[u8],
        options: &PactMemoryOptions,
        cancel: Option<&AtomicBool>,
    ) -> PactResult<Self> {
        let mut state = Self {
            scratch: ScratchPages::create(
                None,
                options.io_chunk_bytes,
                options.scratch_cache_bytes,
            )?,
            batches: CowBTree::from_root(None),
            visited: CowBTree::from_root(None),
            top: None,
            pending: 0,
        };
        // The bitmap directory has already been dropped. Rebuild its exact physical-start
        // membership on disk; read_page alone cannot distinguish a nested record from a start.
        let mut position = HEADER_BYTES;
        while position < mapping.len() {
            super::check_cancel(cancel)?;
            let offset = position as u64;
            let record = read_record(mapping, &mut position)?;
            if record.kind == RecordKind::IndexPage {
                let count = index_page_batch_page_count(record.payload)?;
                (state.batches, _) = state.batches.insert(
                    &mut state.scratch,
                    offset.to_be_bytes().to_vec(),
                    (count as u64).to_le_bytes().to_vec(),
                )?;
            }
        }
        Ok(state)
    }

    fn enqueue(&mut self, address: u64) -> PactResult<bool> {
        let key = address.to_be_bytes();
        if self.visited.get(&self.scratch, &key)?.is_some() {
            return Ok(false);
        }
        let count = self
            .batches
            .get(
                &self.scratch,
                &index_page_batch_address(address).to_be_bytes(),
            )?
            .ok_or_else(|| {
                PactError::corrupt("Pact page does not reference a physical index batch")
            })?;
        let count = crate::pact_file::codec::decode_u64_value(&count, "Pact scratch batch count")?;
        if index_page_ordinal(address) as u64 >= count {
            return Err(PactError::corrupt(
                "Pact index page ordinal is out of range",
            ));
        }
        (self.visited, _) = self
            .visited
            .insert(&mut self.scratch, key.to_vec(), Vec::new())?;
        let pending = self
            .pending
            .checked_add(1)
            .ok_or_else(|| PactError::corrupt("Pact pending page count overflow"))?;
        let mut node = [0_u8; 16];
        node[..8].copy_from_slice(&self.top.unwrap_or(u64::MAX).to_le_bytes());
        node[8..].copy_from_slice(&address.to_le_bytes());
        // Scratch page addresses are byte offsets, not aligned page numbers. Interleaving
        // these 16-byte nodes with pages uses the existing spool's buffers, not a second one.
        self.top = Some(self.scratch.spool_mut().append(&node)?.offset);
        self.pending = pending;
        Ok(true)
    }

    fn pop(&mut self) -> PactResult<Option<u64>> {
        let Some(offset) = self.top else {
            return Ok(None);
        };
        // Only one fixed 16-byte record is materialized, independently of frontier/history.
        let bytes = self
            .scratch
            .spool()
            .read_span(SpoolSpan { offset, len: 16 })?;
        let previous =
            crate::pact_file::codec::decode_u64_value(&bytes[..8], "Pact scratch pending link")?;
        let address =
            crate::pact_file::codec::decode_u64_value(&bytes[8..], "Pact scratch pending page")?;
        self.top = (previous != u64::MAX).then_some(previous);
        self.pending -= 1;
        Ok(Some(address))
    }
}

// Keep this fixed-size state on the stack: boxing the fallback would introduce an extra
// heap allocation outside the explicitly admitted traversal workspace.
#[allow(clippy::large_enum_variant)]
enum Visited {
    Dense(DenseVisited),
    Disk(DiskVisited),
}

impl Visited {
    fn enqueue(&mut self, address: u64) -> PactResult<bool> {
        match self {
            Self::Dense(state) => state.enqueue(address),
            Self::Disk(state) => state.enqueue(address),
        }
    }

    fn pop(&mut self) -> PactResult<Option<u64>> {
        match self {
            Self::Dense(state) => Ok(state.pending.pop()),
            Self::Disk(state) => state.pop(),
        }
    }

    fn measure(&self, report: &mut ReachabilityReport) {
        let (bytes, pending) = match self {
            Self::Dense(state) => (state.workspace_bytes(), state.pending.len()),
            Self::Disk(state) => {
                report.scratch_pages_written = state.scratch.pages_written();
                report.scratch_bytes = state.scratch.scratch_bytes();
                (state.scratch.cache_resident_bytes(), state.pending)
            }
        };
        report.workspace_peak_bytes = report.workspace_peak_bytes.max(bytes);
        report.pending_peak = report.pending_peak.max(pending);
    }
}

pub(super) fn count_reachable_pages_cancelable(
    reader: &impl PageReader,
    mapping: &[u8],
    roots: impl IntoIterator<Item = PactResult<u64>>,
    mut catalog: BatchCatalog,
    options: &PactMemoryOptions,
    cancel: Option<&AtomicBool>,
) -> PactResult<ReachabilityReport> {
    super::check_cancel(cancel)?;
    catalog.budget = catalog.budget.min(options.scratch_cache_bytes);
    let mut report = ReachabilityReport {
        workspace_peak_bytes: catalog.peak_bytes,
        ..ReachabilityReport::default()
    };
    // into_dense consumes and drops ALL rejected allocations before scratch is created.
    let mut visited = match catalog.into_dense() {
        Some(state) => Visited::Dense(state),
        None => Visited::Disk(DiskVisited::new(mapping, options, cancel)?),
    };
    visited.measure(&mut report);
    for root in roots {
        super::check_cancel(cancel)?;
        if visited.enqueue(root?)? {
            report.enqueued_pages += 1;
        }
        visited.measure(&mut report);
    }
    while let Some(address) = visited.pop()? {
        super::check_cancel(cancel)?;
        // Deduplication never replaces page/checksum/reference validation.
        let page = reader.read_page(address)?;
        for reference in page_references(&page)? {
            if visited.enqueue(reference)? {
                report.enqueued_pages += 1;
            }
            visited.measure(&mut report);
        }
        report.pages += 1;
    }
    visited.measure(&mut report);
    Ok(report)
}

/// Stream retained baseline roots instead of building a second, unbudgeted worklist. All
/// roots share one visited set with the current root, including duplicate historical roots.
pub(super) fn live_roots_cancelable<'a>(
    mapping: &'a [u8],
    current: u64,
    cancel: Option<&'a AtomicBool>,
) -> impl Iterator<Item = PactResult<u64>> + 'a {
    let mut position = HEADER_BYTES;
    let mut baseline = false;
    std::iter::once(Ok(current)).chain(std::iter::from_fn(move || {
        while position < mapping.len() {
            if let Err(error) = super::check_cancel(cancel) {
                position = mapping.len();
                return Some(Err(error));
            }
            let record = match read_record(mapping, &mut position) {
                Ok(record) => record,
                Err(error) => {
                    position = mapping.len();
                    return Some(Err(error));
                }
            };
            match record.kind {
                RecordKind::Transaction => {
                    baseline = super::transaction_record_is_baseline(record.payload)
                }
                RecordKind::CompactTransaction => baseline = false,
                RecordKind::IndexDelta if baseline && record.payload.len() == 8 => {
                    return Some(crate::pact_file::codec::decode_u64_value(
                        record.payload,
                        "Pact baseline root",
                    ));
                }
                _ => {}
            }
        }
        None
    }))
}
