//! Filter-based object offset lookup using segment
//! entry points and BinaryFuse8 filters.
//!
//! Replaces the former `all_offsets: Vec<ObjectOffset>`
//! approach with batched segment scans bounded to 64 MiB
//! windows.

use std::collections::HashSet;

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::format::IdSize;
use crate::heap_reader::{HeapSubRecord, HeapSubRecordIter};
use crate::indexer::segment::{SEGMENT_SIZE, SegmentFilter};
use crate::warning::ParseWarning;

/// Marks the byte position of the first sub-record tag
/// at or after a [`SEGMENT_SIZE`] boundary.
///
/// Used by [`batch_lookup_by_filter`] to jump directly
/// into the correct 64 MiB window instead of parsing
/// from the start of a multi-GB HEAP_DUMP_SEGMENT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SegmentEntryPoint {
    /// Zero-based segment index
    /// (`byte_position / SEGMENT_SIZE`).
    pub segment_index: usize,
    /// Absolute byte position (in the records data
    /// section) of the tag byte of the first sub-record
    /// at or after `segment_index * SEGMENT_SIZE`.
    pub scan_offset: usize,
}

/// Tracks segment boundary crossings during heap
/// extraction and emits [`SegmentEntryPoint`] entries.
pub(super) struct EntryPointTracker {
    prev_seg: Option<usize>,
    entry_points: Vec<SegmentEntryPoint>,
}

impl EntryPointTracker {
    pub(super) fn new() -> Self {
        Self {
            prev_seg: None,
            entry_points: Vec::new(),
        }
    }

    /// Records an entry point if `tag_pos` crosses into
    /// a new [`SEGMENT_SIZE`] segment.
    pub(super) fn track(&mut self, tag_pos: usize) {
        let seg = tag_pos / SEGMENT_SIZE;
        if self.prev_seg != Some(seg) {
            self.entry_points.push(SegmentEntryPoint {
                segment_index: seg,
                scan_offset: tag_pos,
            });
            self.prev_seg = Some(seg);
        }
    }

    pub(super) fn finish(self) -> Vec<SegmentEntryPoint> {
        self.entry_points
    }
}

/// Scans sub-records in `data[scan_offset..scan_end]`
/// for INSTANCE_DUMP, PRIM_ARRAY_DUMP, or OBJECT_ARRAY_DUMP
/// whose `object_id` is in `target_ids`.
///
/// A thin filter over [`HeapSubRecordIter`]: the iterator
/// is the single decoder, this function just collects
/// object-bearing records whose ID matches. Returns
/// `(object_id, tag_byte_offset)` pairs, offsets absolute
/// in the records section. `scan_end` is clamped to
/// `data.len()`.
pub(crate) fn scan_segment_for_objects(
    data: &[u8],
    scan_offset: usize,
    scan_end: usize,
    id_size: IdSize,
    target_ids: &HashSet<u64>,
) -> Vec<(u64, u64)> {
    let end = scan_end.min(data.len());
    if scan_offset >= end {
        return Vec::new();
    }
    let mut iter = HeapSubRecordIter::new(&data[scan_offset..end], id_size);
    let mut results = Vec::new();
    while let Some(record) = iter.next() {
        let id = match record {
            HeapSubRecord::Instance { id, .. }
            | HeapSubRecord::PrimArray { id, .. }
            | HeapSubRecord::ObjectArray { id, .. } => id,
            _ => continue,
        };
        if target_ids.contains(&id) {
            results.push((id, scan_offset as u64 + iter.tag_position()));
        }
    }
    results
}

/// Maps each 64 MiB segment index to the heap record
/// byte ranges that overlap it.
///
/// Each entry is `(payload_start_clamped, payload_end_clamped)`
/// in absolute byte offsets.
fn build_segment_range_index(
    heap_ranges: &[crate::indexer::HeapRecordRange],
) -> FxHashMap<usize, Vec<(usize, usize)>> {
    let mut index: FxHashMap<usize, Vec<(usize, usize)>> = FxHashMap::default();
    for hr in heap_ranges {
        let ps = hr.payload_start as usize;
        let Some(pe) = ps.checked_add(hr.payload_length as usize) else {
            continue;
        };
        if pe == 0 || ps >= pe {
            continue;
        }
        let first_seg = ps / SEGMENT_SIZE;
        let last_seg = (pe - 1) / SEGMENT_SIZE;
        for seg in first_seg..=last_seg {
            let seg_start = seg * SEGMENT_SIZE;
            let from = ps.max(seg_start);
            let to = pe;
            index.entry(seg).or_default().push((from, to));
        }
    }
    index
}

/// Performs batched filter-based object lookups across
/// all segments.
///
/// For each filter, checks if any `target_ids` might
/// be in that segment (via BinaryFuse8). If so, scans
/// each HEAP_DUMP_SEGMENT payload that overlaps the
/// 64 MiB window using entry points.
///
/// Returns `(result_map, warnings)`. Callers must pass
/// warnings to `ctx.push_warning()`.
pub(crate) fn batch_lookup_by_filter(
    filters: &[SegmentFilter],
    entry_points: &[SegmentEntryPoint],
    data: &[u8],
    id_size: IdSize,
    target_ids: &HashSet<u64>,
    heap_ranges: &[crate::indexer::HeapRecordRange],
) -> (FxHashMap<u64, u64>, Vec<ParseWarning>) {
    let mut result_map: FxHashMap<u64, u64> = FxHashMap::default();
    let mut warnings: Vec<ParseWarning> = Vec::new();

    if target_ids.is_empty() {
        return (result_map, warnings);
    }

    // Filter order does not affect correctness here: each filter is scanned
    // independently and entry-point lookup is a binary search over
    // entry_points, not filters. One nuance: the merge is first-found-wins,
    // so if a corrupt dump yields the same ID in several segments, the
    // retained offset depends on filter order — harmless for valid dumps.
    // A wrong order degrades nothing (PAR-11).

    // Pre-compute segment_index → [(range_start, range_end)]
    // so the inner loop is O(overlapping ranges per segment)
    // instead of O(all heap ranges).
    let seg_ranges = build_segment_range_index(heap_ranges);

    // Build scan jobs: (scan_start, scan_end, candidates)
    // per filter, then execute in parallel.
    struct ScanJob {
        ranges: Vec<(usize, usize)>,
        candidates: HashSet<u64>,
    }
    let mut jobs: Vec<ScanJob> = Vec::new();

    for filter in filters {
        let candidates: HashSet<u64> = target_ids
            .iter()
            .copied()
            .filter(|id| filter.contains(*id))
            .collect();

        if candidates.is_empty() {
            continue;
        }

        let ep_idx =
            entry_points.binary_search_by_key(&filter.segment_index, |ep| ep.segment_index);
        let scan_start = match ep_idx {
            Ok(i) => entry_points[i].scan_offset,
            Err(_) => {
                warnings.push(ParseWarning::MissingSegmentEntryPoint {
                    segment_index: filter.segment_index,
                });
                continue;
            }
        };

        // Bound the window to the next entry point, not the 64 MiB
        // boundary: a record whose tag is in this segment may have a
        // body that crosses the boundary, and the strict iterator needs
        // the whole record. The next entry point is the first tag of the
        // following window, so [scan_start, scan_end) holds exactly this
        // segment's records, straddlers included (B-1).
        let scan_end = match ep_idx {
            Ok(i) => entry_points
                .get(i + 1)
                .map(|ep| ep.scan_offset)
                .unwrap_or(data.len()),
            Err(_) => data.len(),
        };

        if let Some(ranges) = seg_ranges.get(&filter.segment_index) {
            let clamped: Vec<(usize, usize)> = ranges
                .iter()
                .map(|&(from, to)| (from.max(scan_start), to.min(scan_end)))
                .filter(|(from, to)| from < to)
                .collect();
            if !clamped.is_empty() {
                jobs.push(ScanJob {
                    ranges: clamped,
                    candidates,
                });
            }
        }
    }

    // Execute scans in parallel.
    let per_job: Vec<Vec<(u64, u64)>> = jobs
        .par_iter()
        .map(|job| {
            let mut found = Vec::new();
            for &(from, to) in &job.ranges {
                found.extend(scan_segment_for_objects(
                    data,
                    from,
                    to,
                    id_size,
                    &job.candidates,
                ));
            }
            found
        })
        .collect();

    // Merge results: first-found wins.
    for found in per_job {
        for (id, offset) in found {
            result_map.entry(id).or_insert(offset);
        }
    }

    // Aggregate missing IDs into one warning to avoid flooding the
    // capped warning buffer (PAR-18). Report the lowest missing ID:
    // target_ids is a HashSet, so "first seen" would be nondeterministic.
    let mut missing_count = 0usize;
    let mut lowest = u64::MAX;
    for id in target_ids {
        if !result_map.contains_key(id) {
            missing_count += 1;
            lowest = lowest.min(*id);
        }
    }
    if missing_count > 0 {
        warnings.push(ParseWarning::ObjectIdsNotFound {
            count: missing_count,
            lowest,
        });
    }

    (result_map, warnings)
}

#[cfg(test)]
mod tests {
    use hprof_api::MemoryBudget;

    use super::*;
    use crate::indexer::HeapRecordRange;
    use crate::indexer::segment::SegmentFilterBuilder;
    use crate::warning::ParseWarning;

    /// Creates a single HeapRecordRange covering
    /// [0, data_len).
    fn single_range(data_len: usize) -> Vec<HeapRecordRange> {
        vec![HeapRecordRange {
            payload_start: 0,
            payload_length: data_len as u64,
        }]
    }

    /// Builds raw sub-record bytes for an
    /// INSTANCE_DUMP (sub-tag 0x21).
    fn make_instance_sub(obj_id: u64, class_id: u64, id_size: IdSize) -> Vec<u8> {
        let sz = id_size.as_usize();
        let mut buf = vec![0x21u8];
        buf.extend_from_slice(&obj_id.to_be_bytes()[8 - sz..]);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&class_id.to_be_bytes()[8 - sz..]);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf
    }

    /// Builds a SegmentFilter from raw IDs for
    /// segment 0.
    fn build_filter_seg0(ids: &[u64]) -> Vec<SegmentFilter> {
        let mut builder = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        for &id in ids {
            builder.add(0, id);
        }
        let (filters, _) = builder.finish();
        filters
    }

    // ── 2.4: batch_lookup finds correct offsets ──

    #[test]
    fn batch_lookup_finds_known_objects() {
        let id_size = IdSize::Eight;
        let mut data = Vec::new();
        data.extend(make_instance_sub(0xA, 100, id_size));
        let pos_b = data.len();
        data.extend(make_instance_sub(0xB, 100, id_size));

        let filters = build_filter_seg0(&[0xA, 0xB]);
        let ep = vec![SegmentEntryPoint {
            segment_index: 0,
            scan_offset: 0,
        }];

        let target: HashSet<u64> = [0xA, 0xB].into_iter().collect();
        let ranges = single_range(data.len());
        let (found, _) = batch_lookup_by_filter(&filters, &ep, &data, id_size, &target, &ranges);

        assert_eq!(found.get(&0xA), Some(&0), "0xA at offset 0");
        assert_eq!(
            found.get(&0xB),
            Some(&(pos_b as u64)),
            "0xB at offset {pos_b}"
        );
    }

    #[test]
    fn batch_lookup_finds_known_objects_id4() {
        let id_size = IdSize::Four;
        let mut data = Vec::new();
        data.extend(make_instance_sub(0xA, 100, id_size));
        let pos_b = data.len();
        data.extend(make_instance_sub(0xB, 100, id_size));

        let filters = build_filter_seg0(&[0xA, 0xB]);
        let ep = vec![SegmentEntryPoint {
            segment_index: 0,
            scan_offset: 0,
        }];
        let target: HashSet<u64> = [0xA, 0xB].into_iter().collect();
        let ranges = single_range(data.len());
        let (found, _) = batch_lookup_by_filter(&filters, &ep, &data, id_size, &target, &ranges);

        assert_eq!(found.get(&0xA), Some(&0), "0xA at offset 0 (id=4)");
        assert_eq!(found.get(&0xB), Some(&(pos_b as u64)), "0xB offset (id=4)");
    }

    // ── 2.5: target ID not in any segment ──

    #[test]
    fn batch_lookup_missing_id_absent_from_result() {
        let id_size = IdSize::Eight;
        let data = make_instance_sub(0xA, 100, id_size);
        let filters = build_filter_seg0(&[0xA]);
        let ep = vec![SegmentEntryPoint {
            segment_index: 0,
            scan_offset: 0,
        }];

        let target: HashSet<u64> = [0xDEAD].into_iter().collect();
        let ranges = single_range(data.len());
        let (found, warns) =
            batch_lookup_by_filter(&filters, &ep, &data, id_size, &target, &ranges);

        assert!(!found.contains_key(&0xDEAD), "0xDEAD should not be found");
        assert!(
            warns
                .iter()
                .any(|w| matches!(w, ParseWarning::ObjectIdsNotFound { .. })),
            "must warn about missing ID"
        );
    }

    #[test]
    fn batch_lookup_aggregates_missing_id_warnings() {
        let id_size = IdSize::Eight;
        let data = make_instance_sub(0xA, 100, id_size);
        let filters = build_filter_seg0(&[0xA]);
        let ep = vec![SegmentEntryPoint {
            segment_index: 0,
            scan_offset: 0,
        }];
        let target: HashSet<u64> = (0..500u64).map(|i| 0x1000 + i).collect();
        let ranges = single_range(data.len());
        let (_found, warns) =
            batch_lookup_by_filter(&filters, &ep, &data, id_size, &target, &ranges);
        assert_eq!(
            warns
                .iter()
                .filter(|w| matches!(w, ParseWarning::ObjectIdsNotFound { .. }))
                .count(),
            1,
            "500 missing IDs must collapse to a single aggregated warning"
        );
    }

    // ── 2.6: multiple target IDs in same segment ──

    #[test]
    fn batch_lookup_multiple_ids_same_segment() {
        let id_size = IdSize::Eight;
        let mut data = Vec::new();
        data.extend(make_instance_sub(1, 100, id_size));
        data.extend(make_instance_sub(2, 100, id_size));
        data.extend(make_instance_sub(3, 100, id_size));

        let filters = build_filter_seg0(&[1, 2, 3]);
        let ep = vec![SegmentEntryPoint {
            segment_index: 0,
            scan_offset: 0,
        }];

        let target: HashSet<u64> = [1, 2, 3].into_iter().collect();
        let ranges = single_range(data.len());
        let (found, _) = batch_lookup_by_filter(&filters, &ep, &data, id_size, &target, &ranges);

        assert_eq!(found.len(), 3, "all 3 objects must be found");
    }

    // ── scan_segment_for_objects unit tests ──

    #[test]
    fn scan_finds_instance_dump() {
        let id_size = IdSize::Eight;
        let data = make_instance_sub(42, 100, id_size);

        let target: HashSet<u64> = [42].into_iter().collect();
        let found = scan_segment_for_objects(&data, 0, data.len(), id_size, &target);

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 42);
        assert_eq!(found[0].1, 0);
    }

    #[test]
    fn scan_finds_prim_array_dump() {
        let id_size = IdSize::Eight;
        let mut data = Vec::new();
        data.push(0x23); // PRIM_ARRAY_DUMP
        data.extend_from_slice(&99u64.to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&2u32.to_be_bytes());
        data.push(10); // PRIM_TYPE_INT
        data.extend_from_slice(&[0u8; 8]);

        let target: HashSet<u64> = [99].into_iter().collect();
        let found = scan_segment_for_objects(&data, 0, data.len(), id_size, &target);

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 99);
    }

    #[test]
    fn scan_skips_non_target_objects() {
        let id_size = IdSize::Eight;
        let data = make_instance_sub(1, 100, id_size);

        let target: HashSet<u64> = [999].into_iter().collect();
        let found = scan_segment_for_objects(&data, 0, data.len(), id_size, &target);

        assert!(found.is_empty());
    }

    // ── B-1: record straddling the 64 MiB segment boundary ──

    #[test]
    fn batch_lookup_finds_record_straddling_segment_boundary() {
        let id_size = IdSize::Eight;
        let tag_offset = SEGMENT_SIZE - 10;

        // 64 MiB + 64 bytes, zeroed. The INSTANCE_DUMP tag sits at
        // SEGMENT_SIZE - 10 (segment 0) but its 25-byte body
        // (tag + id + stack_serial + class + num_bytes) ends at
        // SEGMENT_SIZE + 15, past the segment-0/1 boundary.
        let mut data = vec![0u8; SEGMENT_SIZE + 64];
        let record = make_instance_sub(0xAA, 0x50, id_size);
        data[tag_offset..tag_offset + record.len()].copy_from_slice(&record);

        let filters = build_filter_seg0(&[0xAA]);
        // Entry point placed at the record's tag so the scan starts
        // right there instead of walking from offset 0 (which would
        // parse millions of zero-byte GcRootUnknown records).
        let entry_points = vec![SegmentEntryPoint {
            segment_index: 0,
            scan_offset: tag_offset,
        }];
        let heap_ranges = vec![HeapRecordRange {
            payload_start: 0,
            payload_length: (SEGMENT_SIZE + 64) as u64,
        }];
        let target: HashSet<u64> = [0xAA].into_iter().collect();

        let (found, warns) = batch_lookup_by_filter(
            &filters,
            &entry_points,
            &data,
            id_size,
            &target,
            &heap_ranges,
        );

        assert_eq!(
            found.get(&0xAA),
            Some(&(tag_offset as u64)),
            "straddling record must be found at its tag offset"
        );
        assert!(
            !warns
                .iter()
                .any(|w| matches!(w, ParseWarning::ObjectIdsNotFound { .. })),
            "no ObjectIdsNotFound warning expected, got {warns:?}"
        );
    }

    #[test]
    fn batch_lookup_tolerates_unsorted_filters_without_panic() {
        // Non-monotonic segment_index must not panic in release-path logic.
        // This test's only assertion is the absence of a panic: reaching
        // the end of the function body is the pass condition (PAR-11).
        let id_size = IdSize::Eight;
        let mut b1 = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        b1.add(2 * SEGMENT_SIZE, 0xA);
        let (mut f_hi, _) = b1.finish();
        let mut b0 = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        b0.add(0, 0xB);
        let (mut f_lo, _) = b0.finish();
        let mut filters = Vec::new();
        filters.append(&mut f_hi); // seg 2 first — deliberately unsorted
        filters.append(&mut f_lo); // seg 0 second
        let target: HashSet<u64> = [0xA].into_iter().collect();
        let (_found, _warns) = batch_lookup_by_filter(&filters, &[], &[], id_size, &target, &[]);
    }
}
