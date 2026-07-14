//! Per-segment BinaryFuse8 probabilistic filters for
//! object ID lookup.
//!
//! The file is divided into fixed-size [`SEGMENT_SIZE`]
//! slices. During the first pass,
//! [`SegmentFilterBuilder`] collects object IDs keyed by
//! their segment index. Calling
//! [`SegmentFilterBuilder::finish`] produces one
//! [`SegmentFilter`] per non-empty segment.
//!
//! Filters have a ~0.4 % false-positive rate. A `false`
//! result is a guaranteed absence; a `true` result means
//! the object *probably* lives in that segment.

use hprof_api::MemoryBudget;
use rayon::iter::{ParallelDrainRange, ParallelIterator};
use xorf::{BinaryFuse8, Filter};

use crate::warning::ParseWarning;

/// Size of one file segment in bytes (64 MiB).
pub const SEGMENT_SIZE: usize = 64 * 1024 * 1024;

/// A BinaryFuse8 filter covering one 64 MiB slice of
/// the hprof file.
pub(crate) struct SegmentFilter {
    /// Zero-based index of the segment this filter
    /// covers.
    pub segment_index: usize,
    filter: BinaryFuse8,
}

impl SegmentFilter {
    /// Returns `true` if `id` was in the construction
    /// set (or is a false positive, ~0.4 % chance).
    pub(crate) fn contains(&self, id: u64) -> bool {
        self.filter.contains(&id)
    }
}

impl std::fmt::Debug for SegmentFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SegmentFilter {{ segment_index: {} }}",
            self.segment_index
        )
    }
}

/// Fraction of the [`MemoryBudget`] the pending pool may hold.
///
/// The pool is one of several consumers of the budget during heap extraction
/// (segment results, class dumps, the precise index); a quarter is its share.
const PENDING_BUDGET_SHARE: u64 = 4;

/// Bytes per pending object ID.
const BYTES_PER_ID: u64 = size_of::<u64>() as u64;

/// Builds [`SegmentFilter`] instances during the first pass, in parallel.
///
/// IDs accumulate into the currently open 64 MiB slice. When
/// [`add_bucket`](SegmentFilterBuilder::add_bucket) sees a higher slice index,
/// the open slice is *closed* — its ID vector moves into a pending pool rather
/// than being turned into a filter on the spot. Once the pool reaches either
/// threshold it is drained in parallel, one `BinaryFuse8` per slice, and the raw
/// IDs are freed.
///
/// Two thresholds bound the pool:
/// - `flush_slices`: the rayon thread count — enough work to occupy every core.
/// - `flush_ids`: a [`PENDING_BUDGET_SHARE`] fraction of the [`MemoryBudget`],
///   in IDs. This is the threshold that honours the budget: one 64 MiB slice can
///   hold ~2.7 M IDs, so bounding by slice count alone would park hundreds of
///   megabytes.
///
/// **Ordering requirement:** callers must feed IDs in non-decreasing
/// `data_offset` order. Concurrent drain must sort results by `payload_start`
/// before merging.
pub(crate) struct SegmentFilterBuilder {
    current_slice: Option<usize>,
    current_ids: Vec<u64>,
    pending: Vec<(usize, Vec<u64>)>,
    pending_ids: usize,
    flush_slices: usize,
    flush_ids: usize,
    filters: Vec<SegmentFilter>,
    warnings: Vec<ParseWarning>,
}

impl SegmentFilterBuilder {
    /// Creates an empty builder whose pool is bounded by `budget`.
    ///
    /// ## Parameters
    /// - `budget`: [`MemoryBudget`] governing how many IDs may sit unbuilt.
    ///   [`MemoryBudget::Unlimited`] leaves the ID cap unbounded; the slice cap
    ///   still applies.
    pub(crate) fn new(budget: MemoryBudget) -> Self {
        let flush_ids = match budget.bytes() {
            Some(bytes) => {
                usize::try_from(bytes / PENDING_BUDGET_SHARE / BYTES_PER_ID).unwrap_or(usize::MAX)
            }
            None => usize::MAX,
        };
        Self::with_thresholds(rayon::current_num_threads().max(1), flush_ids)
    }

    /// Creates an empty builder with explicit pool thresholds.
    fn with_thresholds(flush_slices: usize, flush_ids: usize) -> Self {
        Self {
            current_slice: None,
            current_ids: Vec::new(),
            pending: Vec::new(),
            pending_ids: 0,
            flush_slices,
            flush_ids,
            filters: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// Records every ID of one 64 MiB slice.
    ///
    /// ## Parameters
    /// - `slice_index`: `data_offset / SEGMENT_SIZE` of every ID in `ids`.
    /// - `ids`: the slice's object IDs, in any order (they are sorted at build).
    ///
    /// Repeated calls for the same `slice_index` append. A higher `slice_index`
    /// closes the open slice. `slice_index` must never decrease.
    // PERF-01 lands this API ahead of its only production caller (PERF-02's
    // parallel heap-extraction path), so it is only exercised by tests today.
    #[allow(dead_code)]
    pub(crate) fn add_bucket(&mut self, slice_index: usize, mut ids: Vec<u64>) {
        debug_assert!(
            self.current_slice.is_none_or(|open| slice_index >= open),
            "slice index must not decrease: {slice_index} after {:?}",
            self.current_slice
        );
        if self.current_slice == Some(slice_index) {
            self.current_ids.append(&mut ids);
        } else {
            self.close_current();
            self.current_slice = Some(slice_index);
            self.current_ids = ids;
        }
        self.maybe_flush();
    }

    /// Records `id` as belonging to the slice that contains `data_offset`.
    ///
    /// Single-ID form of [`add_bucket`](SegmentFilterBuilder::add_bucket), with
    /// the same ordering requirement.
    pub(crate) fn add(&mut self, data_offset: usize, id: u64) {
        let slice_index = data_offset / SEGMENT_SIZE;
        debug_assert!(
            self.current_slice.is_none_or(|open| slice_index >= open),
            "slice index must not decrease: {slice_index} after {:?}",
            self.current_slice
        );
        if self.current_slice != Some(slice_index) {
            self.close_current();
            self.current_slice = Some(slice_index);
        }
        self.current_ids.push(id);
        self.maybe_flush();
    }

    /// Moves the open slice into the pending pool.
    fn close_current(&mut self) {
        if let Some(slice_index) = self.current_slice.take() {
            let ids = std::mem::take(&mut self.current_ids);
            self.pending_ids += ids.len();
            self.pending.push((slice_index, ids));
        }
    }

    /// Drains the pool when either threshold is reached.
    fn maybe_flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        if self.pending.len() >= self.flush_slices || self.pending_ids >= self.flush_ids {
            self.flush();
        }
    }

    /// Builds every pooled slice in parallel and frees its IDs.
    ///
    /// `par_drain` preserves input order, and the pool is filled in increasing
    /// slice order, so filters and warnings come out ordered regardless of the
    /// thread count.
    fn flush(&mut self) {
        let built: Vec<Result<SegmentFilter, ParseWarning>> =
            self.pending.par_drain(..).map(build_slice_filter).collect();
        self.pending_ids = 0;
        for outcome in built {
            match outcome {
                Ok(filter) => self.filters.push(filter),
                Err(warning) => self.warnings.push(warning),
            }
        }
    }

    /// Closes the open slice, drains the pool, and returns
    /// `(filters, warnings)`.
    ///
    /// Filters are sorted by `segment_index` — required by
    /// `batch_lookup_by_filter`. With ordered input they are already sorted; the
    /// sort is a safety net that costs nothing on sorted data.
    pub(crate) fn finish(mut self) -> (Vec<SegmentFilter>, Vec<ParseWarning>) {
        self.close_current();
        self.flush();
        self.filters.sort_unstable_by_key(|f| f.segment_index);
        (self.filters, self.warnings)
    }

    /// Returns the number of segment filters already built.
    #[cfg(test)]
    pub(crate) fn completed_count(&self) -> usize {
        self.filters.len()
    }

    /// Returns the number of IDs held but not yet built — pooled plus open.
    #[cfg(test)]
    pub(crate) fn pending_id_count(&self) -> usize {
        self.pending_ids + self.current_ids.len()
    }

    /// Returns the ID cap that triggers a flush.
    #[cfg(test)]
    pub(crate) fn flush_ids_threshold(&self) -> usize {
        self.flush_ids
    }
}

/// Sorts, dedups, and builds the `BinaryFuse8` for one slice.
///
/// This is the work that runs in parallel. A construction failure becomes a
/// [`ParseWarning::SegmentFilterBuildFailed`] rather than an error.
fn build_slice_filter(entry: (usize, Vec<u64>)) -> Result<SegmentFilter, ParseWarning> {
    let (segment_index, mut ids) = entry;
    ids.sort_unstable();
    ids.dedup();
    match BinaryFuse8::try_from(ids.as_slice()) {
        Ok(filter) => Ok(SegmentFilter {
            segment_index,
            filter,
        }),
        Err(e) => Err(ParseWarning::SegmentFilterBuildFailed {
            segment_index,
            id_count: ids.len(),
            error: e.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use hprof_api::MemoryBudget;

    use super::*;

    /// A builder with a pool large enough that nothing flushes until `finish`.
    fn lazy_builder() -> SegmentFilterBuilder {
        SegmentFilterBuilder::with_thresholds(usize::MAX, usize::MAX)
    }

    /// A builder that flushes as soon as a single slice closes.
    fn eager_builder() -> SegmentFilterBuilder {
        SegmentFilterBuilder::with_thresholds(1, usize::MAX)
    }

    #[test]
    fn build_empty_returns_empty_vec() {
        let builder = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        let (filters, _) = builder.finish();
        assert!(filters.is_empty());
    }

    #[test]
    fn add_single_id_produces_one_filter_segment_0() {
        let mut builder = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        builder.add(0, 42);
        let (filters, _) = builder.finish();
        assert_eq!(filters.len(), 1);
        assert_eq!(filters[0].segment_index, 0);
        assert!(filters[0].contains(42));
    }

    #[test]
    fn add_id_at_segment_size_offset_produces_segment_1() {
        let mut builder = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        builder.add(SEGMENT_SIZE, 99);
        let (filters, _) = builder.finish();
        assert_eq!(filters.len(), 1);
        assert_eq!(filters[0].segment_index, 1);
        assert!(filters[0].contains(99));
    }

    #[test]
    fn two_segments_two_filters_correct_membership() {
        let mut builder = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        builder.add(0, 500);
        builder.add(3 * SEGMENT_SIZE + 100, 1001);
        builder.add(3 * SEGMENT_SIZE + 200, 1002);
        let (filters, _) = builder.finish();
        assert_eq!(filters.len(), 2);
        assert_eq!(filters[0].segment_index, 0);
        assert_eq!(filters[1].segment_index, 3);
        assert!(filters[1].contains(1001));
        assert!(filters[1].contains(1002));
    }

    #[test]
    fn duplicate_ids_same_segment_deduped() {
        let mut builder = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        builder.add(0, 77);
        builder.add(100, 77);
        builder.add(200, 77);
        let (filters, _) = builder.finish();
        assert_eq!(filters.len(), 1);
        assert!(filters[0].contains(77));
    }

    #[test]
    fn filters_sorted_by_segment_index() {
        let mut builder = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        builder.add(0, 30);
        builder.add(SEGMENT_SIZE, 20);
        builder.add(3 * SEGMENT_SIZE, 10);
        let (filters, _) = builder.finish();
        assert_eq!(filters.len(), 3);
        assert_eq!(filters[0].segment_index, 0);
        assert_eq!(filters[1].segment_index, 1);
        assert_eq!(filters[2].segment_index, 3);
    }

    #[test]
    fn closed_slice_parks_in_pending_instead_of_building() {
        let mut builder = lazy_builder();
        builder.add(0, 42);
        builder.add(100, 43);
        builder.add(SEGMENT_SIZE, 99);
        assert_eq!(
            builder.completed_count(),
            0,
            "a closed slice must park in the pool, not build inline"
        );
        assert_eq!(
            builder.pending_id_count(),
            3,
            "2 parked ids from slice 0 plus 1 open id from slice 1"
        );
        let (filters, _) = builder.finish();
        assert_eq!(filters.len(), 2);
    }

    #[test]
    fn flush_slices_threshold_builds_and_frees() {
        let mut builder = eager_builder();
        builder.add(0, 42);
        builder.add(SEGMENT_SIZE, 99);
        assert_eq!(
            builder.completed_count(),
            1,
            "slice 0 must be built once the pool reaches flush_slices"
        );
        assert_eq!(
            builder.pending_id_count(),
            1,
            "only slice 1's open id remains; slice 0's ids were freed"
        );
    }

    #[test]
    fn flush_ids_threshold_builds_before_flush_slices() {
        // flush_slices is unreachable; only the ID-count cap can trigger a flush.
        let mut builder = SegmentFilterBuilder::with_thresholds(usize::MAX, 2);
        builder.add(0, 10);
        builder.add(100, 11);
        builder.add(SEGMENT_SIZE, 12);
        assert_eq!(
            builder.completed_count(),
            1,
            "slice 0 parked 2 ids, reaching flush_ids = 2"
        );
    }

    #[test]
    fn tight_budget_lowers_flush_ids() {
        // 64 bytes / 4 (pool share) / 8 (bytes per id) = 2 ids.
        let builder = SegmentFilterBuilder::new(MemoryBudget::from_bytes(64));
        assert_eq!(builder.flush_ids_threshold(), 2);
    }

    #[test]
    fn unlimited_budget_leaves_flush_ids_unbounded() {
        let builder = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        assert_eq!(builder.flush_ids_threshold(), usize::MAX);
    }

    #[test]
    fn consecutive_buckets_in_same_slice_produce_one_filter() {
        let mut builder = SegmentFilterBuilder::new(MemoryBudget::Unlimited);
        builder.add_bucket(0, vec![1, 2]);
        builder.add_bucket(0, vec![3, 4]);
        builder.add_bucket(1, vec![5]);
        let (filters, _) = builder.finish();
        assert_eq!(filters.len(), 2, "slice 0 must yield one filter, not two");
        assert_eq!(filters[0].segment_index, 0);
        assert!(filters[0].contains(1));
        assert!(filters[0].contains(4));
        assert_eq!(filters[1].segment_index, 1);
        assert!(filters[1].contains(5));
    }

    #[test]
    fn flush_cadence_does_not_change_the_output() {
        let feed = |b: &mut SegmentFilterBuilder| {
            for slice in 0..6usize {
                b.add_bucket(slice, vec![slice as u64 * 10, slice as u64 * 10 + 1]);
            }
        };

        let mut eager = eager_builder();
        feed(&mut eager);
        let (eager_filters, eager_warnings) = eager.finish();

        let mut lazy = lazy_builder();
        feed(&mut lazy);
        let (lazy_filters, lazy_warnings) = lazy.finish();

        let indices = |fs: &[SegmentFilter]| fs.iter().map(|f| f.segment_index).collect::<Vec<_>>();
        assert_eq!(indices(&eager_filters), indices(&lazy_filters));
        assert_eq!(eager_warnings.len(), lazy_warnings.len());
        // Only true members are compared: BinaryFuse8's `uniform-random`
        // fill makes non-member `contains()` results differ between two
        // independent builds. Flush cadence must never drop a member.
        for (e, l) in eager_filters.iter().zip(lazy_filters.iter()) {
            let s = e.segment_index as u64;
            for member in [s * 10, s * 10 + 1] {
                assert!(e.contains(member), "eager filter dropped member {member}");
                assert!(l.contains(member), "lazy filter dropped member {member}");
            }
        }
    }
}
