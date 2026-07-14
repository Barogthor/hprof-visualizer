//! Heap segment object extraction — sequential and
//! parallel paths.

use std::ops::Range;

use hprof_api::{MemoryBudget, ProgressNotifier};

use super::hprof_primitives::PARALLEL_THRESHOLD;
use super::offset_lookup::{EntryPointTracker, SegmentEntryPoint};
use super::{ClassDumpEntry, HeapExtractionOutput, RawFrameRoot, RawThreadObject};
use crate::format::IdSize;
use crate::heap_reader::{HeapSubRecord, HeapSubRecordIter};
use crate::indexer::HeapRecordRange;
use crate::indexer::segment::{SEGMENT_SIZE, SegmentFilterBuilder};
use crate::warning::{ParseWarning, WarningSink};

/// Estimated average size (in bytes) of a heap
/// sub-record, used to pre-allocate chunk result
/// vectors. Derived from empirical observation of
/// typical Java heap dumps.
const AVG_HEAP_RECORD_SIZE_ESTIMATE: usize = 40;

/// Every object ID found in one 64 MiB file slice.
///
/// The unit the [`SegmentFilterBuilder`] consumes: one slice's worth of IDs,
/// grouped by the worker that decoded them rather than by the main thread.
pub(super) struct FilterBucket {
    /// `data_offset / SEGMENT_SIZE` of every ID in `ids`.
    pub(super) slice_index: usize,
    /// Object IDs (`u64`) decoded from this slice, in insertion order.
    pub(super) ids: Vec<u64>,
}

/// Groups object IDs by the 64 MiB slice that contains them.
///
/// `tag_pos` increases monotonically within a chunk, so a new ID can only extend
/// the last bucket or open a new one — a single comparison, no map lookup.
pub(super) struct BucketAccumulator {
    buckets: Vec<FilterBucket>,
    /// Capacity reserved for the first bucket, from the chunk's record estimate.
    cap_hint: usize,
}

impl BucketAccumulator {
    /// Creates an empty accumulator.
    ///
    /// ## Parameters
    /// - `cap_hint`: estimated ID count for the chunk. Reserved on the first
    ///   bucket only; a chunk straddling a slice boundary lets later buckets grow
    ///   normally rather than over-reserving for each.
    pub(super) fn new(cap_hint: usize) -> Self {
        Self {
            buckets: Vec::new(),
            cap_hint,
        }
    }

    /// Records `id`, found at absolute file offset `tag_pos`.
    pub(super) fn push_id(&mut self, tag_pos: usize, id: u64) {
        let slice_index = tag_pos / SEGMENT_SIZE;
        match self.buckets.last_mut() {
            Some(bucket) if bucket.slice_index == slice_index => bucket.ids.push(id),
            _ => {
                let capacity = if self.buckets.is_empty() {
                    self.cap_hint
                } else {
                    0
                };
                let mut ids = Vec::with_capacity(capacity);
                ids.push(id);
                self.buckets.push(FilterBucket { slice_index, ids });
            }
        }
    }

    /// Returns `true` when no ID was recorded.
    pub(super) fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }

    /// Consumes the accumulator, yielding its buckets in ascending slice order.
    pub(super) fn into_buckets(self) -> Vec<FilterBucket> {
        self.buckets
    }

    /// Borrows the accumulated buckets in ascending slice order.
    #[cfg(test)]
    pub(super) fn buckets(&self) -> &[FilterBucket] {
        &self.buckets
    }
}

/// Per-worker output from heap segment extraction.
pub(super) struct HeapSegmentResult {
    pub(super) filter_buckets: BucketAccumulator,
    pub(super) segment_entry_points: Vec<SegmentEntryPoint>,
    pub(super) raw_frame_roots: Vec<RawFrameRoot>,
    pub(super) raw_thread_objects: Vec<RawThreadObject>,
    pub(super) class_dumps: Vec<ClassDumpEntry>,
    pub(super) warnings: Vec<ParseWarning>,
    /// Set when the segment had unrecognised or
    /// truncated sub-tags.
    pub(super) has_parse_anomaly: bool,
}

impl HeapSegmentResult {
    fn is_empty(&self) -> bool {
        self.filter_buckets.is_empty()
            && self.class_dumps.is_empty()
            && self.raw_frame_roots.is_empty()
            && self.raw_thread_objects.is_empty()
            && self.warnings.is_empty()
    }

    /// Creates a result whose bucket accumulator reserves capacity for an
    /// estimated `est` object IDs.
    pub(super) fn new_with_capacity(est: usize) -> Self {
        Self {
            filter_buckets: BucketAccumulator::new(est),
            segment_entry_points: Vec::new(),
            raw_frame_roots: Vec::new(),
            raw_thread_objects: Vec::new(),
            class_dumps: Vec::new(),
            warnings: Vec::new(),
            has_parse_anomaly: false,
        }
    }
}

/// Wrapper around one or more [`HeapSegmentResult`]
/// chunks extracted from a single heap segment.
///
/// Abstracts whether a segment was extracted as a single
/// chunk or split into N chunks. The caller merges via
/// [`HeapSegmentParsingResult::merge_into`] without
/// knowing the chunk count.
pub(super) struct HeapSegmentParsingResult {
    pub(super) chunks: Vec<HeapSegmentResult>,
}

impl HeapSegmentParsingResult {
    pub(super) fn new(chunks: Vec<HeapSegmentResult>) -> Self {
        Self { chunks }
    }

    /// Merges all chunks into the output accumulator.
    pub(super) fn merge_into(self, output: &mut HeapExtractionOutput) {
        for chunk in self.chunks {
            merge_segment_result(output, chunk);
        }
    }
}

/// Extracts heap sub-record data from a single segment,
/// producing one or more chunks bounded by
/// `max_chunk_bytes`.
///
/// When `max_chunk_bytes >= payload.len()`, produces a
/// single chunk (no-op, identical to pre-chunking
/// behavior).
pub(super) fn extract_heap_segment(
    payload: &[u8],
    data_offset: usize,
    id_size: IdSize,
    max_chunk_bytes: usize,
) -> HeapSegmentParsingResult {
    let chunk_est = max_chunk_bytes.min(payload.len()) / AVG_HEAP_RECORD_SIZE_ESTIMATE;
    let mut chunks: Vec<HeapSegmentResult> = Vec::new();
    let mut result = HeapSegmentResult::new_with_capacity(chunk_est);
    let mut next_checkpoint = max_chunk_bytes;
    let mut ep_tracker = EntryPointTracker::new();

    let mut iter = HeapSubRecordIter::new(payload, id_size);

    while let Some(record) = iter.next() {
        let tag_pos = data_offset + iter.tag_position() as usize;
        ep_tracker.track(tag_pos);

        match record {
            HeapSubRecord::GcRootJavaFrame {
                object_id,
                thread_serial,
                frame_number,
            } => {
                result.raw_frame_roots.push(RawFrameRoot {
                    object_id,
                    thread_serial,
                    frame_number,
                });
            }
            HeapSubRecord::GcRootThreadObj {
                object_id,
                thread_serial,
                ..
            } => {
                result.raw_thread_objects.push(RawThreadObject {
                    object_id,
                    thread_serial,
                });
            }
            HeapSubRecord::ClassDump(info) => {
                let info = *info;
                if info.partial {
                    result.warnings.push(ParseWarning::PartialClassDump {
                        offset: tag_pos,
                        class_object_id: info.class_object_id,
                    });
                }
                result.class_dumps.push(ClassDumpEntry {
                    class_object_id: info.class_object_id,
                    info,
                });
            }
            HeapSubRecord::Instance { id, .. }
            | HeapSubRecord::ObjectArray { id, .. }
            | HeapSubRecord::PrimArray { id, .. } => {
                result.filter_buckets.push_id(tag_pos, id);
            }
            HeapSubRecord::GcRootOther { .. } => {}
        }

        let pos = iter.position() as usize;
        if pos >= next_checkpoint {
            chunks.push(result);
            result = HeapSegmentResult::new_with_capacity(chunk_est);
            next_checkpoint += max_chunk_bytes;
        }
    }

    let pos = iter.position() as usize;
    if pos < payload.len() {
        result.has_parse_anomaly = true;
        result.warnings.push(ParseWarning::HeapSegmentTruncated {
            offset: data_offset + pos,
            bytes_unread: payload.len() - pos,
        });
    }

    if !result.is_empty() {
        chunks.push(result);
    }
    let entry_points = ep_tracker.finish();
    if let Some(first) = chunks.first_mut() {
        first.segment_entry_points = entry_points;
    }
    HeapSegmentParsingResult::new(chunks)
}

/// Merges a per-segment result into the output
/// accumulator.
pub(super) fn merge_segment_result(
    output: &mut HeapExtractionOutput,
    seg_result: HeapSegmentResult,
) {
    for bucket in seg_result.filter_buckets.into_buckets() {
        output
            .seg_builder
            .add_bucket(bucket.slice_index, bucket.ids);
    }
    for ep in seg_result.segment_entry_points {
        let already = output
            .segment_entry_points
            .iter()
            .any(|e| e.segment_index == ep.segment_index);
        if !already {
            output.segment_entry_points.push(ep);
        }
    }
    output.raw_frame_roots.extend(seg_result.raw_frame_roots);
    output
        .raw_thread_objects
        .extend(seg_result.raw_thread_objects);
    output.class_dumps.extend(seg_result.class_dumps);
    output.has_heap_parse_anomalies |= seg_result.has_parse_anomaly;
    output.warnings.extend(seg_result.warnings);
}

/// Minimum chunk size to avoid micro-chunking overhead.
const CHUNK_FLOOR: usize = 64 * 1024 * 1024;

/// Minimum inter-segment batch payload to prevent
/// degenerate micro-batching when the resolved budget is
/// small but non-zero (e.g. `budget_bytes = 1`; a `0`
/// budget resolves to `MemoryBudget::Unlimited` upstream and
/// never reaches this floor).
const BATCH_FLOOR: u64 = 64 * 1024 * 1024;

/// Groups contiguous segments into batches whose
/// cumulative payload does not exceed
/// `max_batch_payload`.
///
/// A single segment exceeding `max_batch_payload` is
/// placed in its own solo batch (never skipped).
/// Returns index ranges into `ranges`.
pub(super) fn compute_batch_ranges(
    ranges: &[HeapRecordRange],
    max_batch_payload: u64,
) -> Vec<Range<usize>> {
    if ranges.is_empty() {
        return Vec::new();
    }
    let mut batches = Vec::new();
    let mut batch_start = 0;
    let mut batch_payload = 0u64;

    for (i, r) in ranges.iter().enumerate() {
        let projected = batch_payload.saturating_add(r.payload_length);
        if projected > max_batch_payload && batch_start < i {
            batches.push(batch_start..i);
            batch_start = i;
            batch_payload = 0;
        }
        batch_payload += r.payload_length;
    }

    if batch_start < ranges.len() {
        batches.push(batch_start..ranges.len());
    }

    batches
}

/// Extracts all heap segments — parallel or sequential
/// depending on total heap size and thread count.
/// Reports byte-level progress via
/// [`ProgressNotifier::heap_bytes_extracted`].
pub(super) fn extract_all(
    data: &[u8],
    id_size: IdSize,
    heap_record_ranges: &[HeapRecordRange],
    budget: MemoryBudget,
    notifier: &mut ProgressNotifier,
) -> HeapExtractionOutput {
    let mut output = HeapExtractionOutput {
        seg_builder: SegmentFilterBuilder::new(budget),
        segment_entry_points: Vec::new(),
        raw_frame_roots: Vec::new(),
        raw_thread_objects: Vec::new(),
        class_dumps: Vec::new(),
        warnings: WarningSink::default(),
        has_heap_parse_anomalies: false,
    };

    let total_heap_bytes: u64 = heap_record_ranges.iter().map(|r| r.payload_length).sum();

    // Intra-segment chunk size (story 10.2).
    let max_chunk_bytes = match budget.bytes() {
        Some(b) => {
            let b = usize::try_from(b).unwrap_or(usize::MAX);
            let per_thread = b / rayon::current_num_threads().max(1);
            per_thread.max(CHUNK_FLOOR)
        }
        None => usize::MAX,
    };

    // Inter-segment batch payload limit (story 10.3).
    let max_batch_payload: u64 = budget
        .bytes()
        .map(|b| b.max(BATCH_FLOOR))
        .unwrap_or(u64::MAX);

    // Parallel path: total heap >= threshold AND more
    // than 1 rayon thread available.
    if total_heap_bytes >= PARALLEL_THRESHOLD && rayon::current_num_threads() > 1 {
        #[cfg(feature = "dev-profiling")]
        let _par_span = tracing::info_span!("parallel_heap_extraction").entered();

        let batches = compute_batch_ranges(heap_record_ranges, max_batch_payload);

        let mut bytes_done: u64 = 0;

        for (batch_idx, batch_range) in batches.iter().enumerate() {
            let batch = &heap_record_ranges[batch_range.clone()];

            #[cfg(feature = "dev-profiling")]
            {
                let batch_payload: u64 = batch.iter().map(|r| r.payload_length).sum();
                tracing::info!(
                    "heap extraction batch {}/{}: \
                     {} segment(s), {} bytes payload, \
                     limit {} bytes",
                    batch_idx + 1,
                    batches.len(),
                    batch.len(),
                    batch_payload,
                    max_batch_payload,
                );
            }
            #[cfg(not(feature = "dev-profiling"))]
            let _ = batch_idx;

            let (tx, rx) = std::sync::mpsc::channel();

            rayon::in_place_scope(|s| {
                for r in batch {
                    let start = r.payload_start as usize;
                    let Some(end) = start.checked_add(r.payload_length as usize) else {
                        continue;
                    };
                    if end > data.len() {
                        continue;
                    }
                    let tx = tx.clone();
                    s.spawn(move |_| {
                        let result = extract_heap_segment(
                            &data[start..end],
                            start,
                            id_size,
                            max_chunk_bytes,
                        );
                        let _ = tx.send((r.payload_start, r.payload_length, result));
                    });
                }
                drop(tx);
            });

            let mut batch_results: Vec<_> = rx.into_iter().collect();
            batch_results.sort_unstable_by_key(|(start, _, _)| *start);
            for (_, payload_len, result) in batch_results.drain(..) {
                result.merge_into(&mut output);
                bytes_done += payload_len;
                notifier.heap_bytes_extracted(bytes_done, total_heap_bytes);
            }
        }
    } else {
        #[cfg(feature = "dev-profiling")]
        let _seq_span = tracing::info_span!("sequential_heap_extraction").entered();

        let mut bytes_done: u64 = 0;
        for r in heap_record_ranges {
            let start = r.payload_start as usize;
            let Some(end) = start.checked_add(r.payload_length as usize) else {
                continue;
            };
            if end > data.len() {
                continue;
            }
            let parsing_result =
                extract_heap_segment(&data[start..end], start, id_size, max_chunk_bytes);
            parsing_result.merge_into(&mut output);
            bytes_done += r.payload_length;
            notifier.heap_bytes_extracted(bytes_done, total_heap_bytes);
        }
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_in_one_slice_yield_one_bucket_in_insertion_order() {
        let mut acc = BucketAccumulator::new(0);
        acc.push_id(0, 10);
        acc.push_id(100, 11);
        acc.push_id(SEGMENT_SIZE - 1, 12);
        let buckets = acc.into_buckets();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].slice_index, 0);
        assert_eq!(buckets[0].ids, vec![10, 11, 12]);
    }

    #[test]
    fn crossing_one_boundary_yields_two_ascending_buckets() {
        let mut acc = BucketAccumulator::new(0);
        acc.push_id(SEGMENT_SIZE - 1, 10);
        acc.push_id(SEGMENT_SIZE, 11);
        acc.push_id(SEGMENT_SIZE + 5, 12);
        let buckets = acc.into_buckets();
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].slice_index, 0);
        assert_eq!(buckets[0].ids, vec![10]);
        assert_eq!(buckets[1].slice_index, 1);
        assert_eq!(buckets[1].ids, vec![11, 12]);
    }

    #[test]
    fn crossing_two_boundaries_yields_three_ascending_buckets() {
        let mut acc = BucketAccumulator::new(0);
        acc.push_id(0, 10);
        acc.push_id(SEGMENT_SIZE, 11);
        acc.push_id(2 * SEGMENT_SIZE, 12);
        let buckets = acc.into_buckets();
        let indices: Vec<usize> = buckets.iter().map(|b| b.slice_index).collect();
        assert_eq!(indices, vec![0, 1, 2]);
    }

    #[test]
    fn no_ids_yields_no_buckets() {
        let acc = BucketAccumulator::new(64);
        assert!(acc.is_empty());
        assert!(
            acc.into_buckets().is_empty(),
            "an empty accumulator must not emit a bucket"
        );
    }
}
