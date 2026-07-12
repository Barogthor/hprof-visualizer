//! Indexing subsystem: builds in-memory lookup structures from a sequential
//! hprof file pass.
//!
//! - [`precise`] — [`precise::PreciseIndex`]: five `HashMap` collections for
//!   O(1) lookup of structural records.
//! - [`first_pass`] — [`first_pass::run_first_pass`]: single sequential scan
//!   that populates a [`precise::PreciseIndex`] and returns an [`IndexResult`].
//! - [`segment`] — [`segment::SegmentFilter`]: per-64-MiB BinaryFuse8 filters
//!   for fast candidate-segment lookup by object ID.

pub mod first_pass;
pub(crate) mod precise;
pub(crate) mod segment;
pub(crate) mod validation;

use precise::PreciseIndex;
use segment::SegmentFilter;

/// A single `HEAP_DUMP` or `HEAP_DUMP_SEGMENT` record
/// location. Offsets are relative to the records section.
///
/// # Invariant
/// `payload_start + payload_length <= records_len`, enforced
/// at construction by `scan_records`
/// (`first_pass/record_scan.rs:107-129`). The fields are `pub`,
/// so a hand-built range (checkpoint, index serialisation)
/// could violate it; every consumer must therefore still
/// `checked_add` defensively and skip a range that overflows
/// or exceeds the data, never panic (PAR-14).
#[derive(Debug, Clone, Copy)]
pub struct HeapRecordRange {
    /// Byte offset of the payload start within the
    /// records section.
    pub payload_start: u64,
    /// Length of the payload in bytes.
    pub payload_length: u64,
}

/// Post-extraction allocation diagnostics.
///
/// Captures entry point count, filter lookup timing,
/// and `PreciseIndex` heap size.
///
/// Only available with the `test-utils` feature.
#[cfg(feature = "test-utils")]
#[derive(Debug, Default, Clone, Copy)]
pub struct DiagnosticInfo {
    /// Number of segment entry points recorded
    /// during extraction.
    pub entry_point_count: usize,
    /// Time spent in batched filter lookups during
    /// thread resolution (milliseconds).
    pub filter_lookup_ms: u64,
    /// Estimated heap bytes of the `PreciseIndex`
    /// structures, computed via
    /// [`hprof_api::MemorySize`].
    pub precise_index_heap_bytes: usize,
}

/// Result of a tolerant first-pass index run.
///
/// All non-fatal errors are collected in `warnings` rather than propagated.
/// Use [`IndexResult::percent_indexed`] to derive the success ratio.
///
/// Note: `records_attempted` counts only **known** record types whose payload
/// window was within bounds. Unknown tags are silently skipped and not counted.
#[derive(Debug)]
pub struct IndexResult {
    /// Populated structural index.
    pub index: PreciseIndex,
    /// Typed, per-variant-capped parse warnings (PAR-06).
    pub warnings: Vec<crate::warning::ParseWarning>,
    /// Records where the header was valid and payload window was within bounds.
    pub records_attempted: u64,
    /// Records successfully parsed and inserted into the index.
    pub records_indexed: u64,
    /// Per-segment BinaryFuse8 filters built from heap dump records.
    pub(crate) segment_filters: Vec<SegmentFilter>,
    /// Location of every `HEAP_DUMP` (0x0C) and
    /// `HEAP_DUMP_SEGMENT` (0x1C) record.
    pub heap_record_ranges: Vec<HeapRecordRange>,
    /// `true` when at least one heap segment had
    /// unrecognised or truncated sub-tags.
    pub has_heap_parse_anomalies: bool,
    /// Byte position of the first sub-record at or after each
    /// 64 MiB boundary, sorted by `segment_index`.
    ///
    /// Lets runtime resolution jump into the right window
    /// instead of re-parsing a multi-GB segment (PAR-15).
    pub(crate) entry_points: Vec<first_pass::offset_lookup::SegmentEntryPoint>,
    /// Post-extraction allocation diagnostics.
    ///
    /// Only populated with the `test-utils` feature.
    #[cfg(feature = "test-utils")]
    pub diagnostics: DiagnosticInfo,
}

impl IndexResult {
    /// Returns the percentage of attempted records successfully indexed.
    ///
    /// Returns `100.0` when no records were attempted (empty file).
    pub fn percent_indexed(&self) -> f64 {
        if self.records_attempted == 0 {
            return 100.0;
        }
        self.records_indexed as f64 / self.records_attempted as f64 * 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_result(attempted: u64, indexed: u64) -> IndexResult {
        IndexResult {
            index: PreciseIndex::new(),
            warnings: Vec::new(),
            records_attempted: attempted,
            records_indexed: indexed,
            segment_filters: Vec::new(),
            heap_record_ranges: Vec::new(),
            has_heap_parse_anomalies: false,
            entry_points: Vec::new(),
            #[cfg(feature = "test-utils")]
            diagnostics: DiagnosticInfo::default(),
        }
    }

    #[test]
    fn percent_indexed_zero_attempted_returns_100() {
        let r = make_result(0, 0);
        assert_eq!(r.percent_indexed(), 100.0);
    }

    #[test]
    fn percent_indexed_all_indexed_returns_100() {
        let r = make_result(10, 10);
        assert_eq!(r.percent_indexed(), 100.0);
    }

    #[test]
    fn percent_indexed_partial_returns_correct_ratio() {
        let r = make_result(10, 8);
        assert_eq!(r.percent_indexed(), 80.0);
    }
}
