//! Top-level entry point for opening and indexing an hprof file.
//!
//! [`HprofFile`] memory-maps the file, parses its header, and runs the
//! first-pass indexer in one call, making all structural metadata available
//! via [`HprofFile::index`] after construction. Truncated or corrupted
//! records are non-fatal and collected in [`HprofFile::stats`].
//!
//! Use [`HprofFile::from_path_with_progress`] to receive byte-offset callbacks
//! during indexing, or [`HprofFile::from_path`] for a no-op convenience
//! wrapper.

use std::path::Path;

use hprof_api::{MemoryBudget, NullProgressObserver, ParseProgressObserver, ProgressNotifier};
use memmap2::Mmap;

use crate::indexer::first_pass::offset_lookup::SegmentEntryPoint;
use crate::indexer::segment::SEGMENT_SIZE;
use crate::indexer::{first_pass::run_first_pass, precise::PreciseIndex, segment::SegmentFilter};
use crate::{HprofError, HprofHeader, open_readonly, parse_header};

/// Statistics collected during the first-pass indexing of an hprof file.
///
/// Groups the three observable outputs of the indexer: parse warnings,
/// and record counts used to compute the indexing ratio.
#[derive(Debug)]
pub struct IndexStats {
    /// Typed non-fatal warnings collected during indexing (PAR-06).
    pub warnings: Vec<crate::warning::ParseWarning>,
    /// Known-type records whose header and payload window were within bounds.
    pub records_attempted: u64,
    /// Records successfully parsed and inserted into the index.
    pub records_indexed: u64,
    /// `true` when at least one heap segment had unrecognised
    /// or truncated sub-tags, meaning BinaryFuse filter
    /// coverage may be incomplete.
    pub has_heap_parse_anomalies: bool,
}

/// An open hprof file with a parsed header and populated structural index.
///
/// ## Fields
/// - `index`: [`PreciseIndex`] — O(1) lookup maps for all structural records.
/// - `stats`: [`IndexStats`] — warnings and record counts from the indexing pass.
///
/// Use [`HprofFile::id_size`] to retrieve the ID width from the file header.
/// The internal `mmap` field keeps the memory mapping alive and is used
/// by [`HprofFile::resolve_string`] to lazily decode string content.
#[derive(Debug)]
pub struct HprofFile {
    /// Memory mapping — used by `resolve_string` and kept alive for
    /// the duration of this struct's lifetime.
    mmap: Mmap,
    /// Parsed hprof file header (crate-internal; use [`HprofFile::id_size`]).
    pub(crate) header: HprofHeader,
    /// O(1) lookup index built from the first sequential pass.
    pub index: PreciseIndex,
    /// Statistics and warnings from the indexing pass.
    pub stats: IndexStats,
    /// Probabilistic per-segment filters for object ID resolution.
    pub(crate) segment_filters: Vec<SegmentFilter>,
    /// Byte offset of the first record (immediately after the file header).
    pub(crate) records_start: usize,
    /// Location of every HEAP_DUMP / HEAP_DUMP_SEGMENT record.
    pub(crate) heap_record_ranges: Vec<crate::indexer::HeapRecordRange>,
    /// Sorted first-sub-record positions per 64 MiB segment.
    pub(crate) entry_points: Vec<SegmentEntryPoint>,
    /// The budget this file was indexed under (see [`HprofFile::budget`]).
    budget: MemoryBudget,
}

impl HprofFile {
    /// Opens `path` as a read-only mmap, parses the
    /// header, and indexes all structural records,
    /// reporting progress through the observer.
    ///
    /// Truncated or corrupted records are non-fatal:
    /// they are collected in [`HprofFile::stats`]
    /// and indexing continues where possible.
    ///
    /// ## Errors
    /// - [`HprofError::MmapFailed`] — file not found or
    ///   OS mapping failed.
    /// - [`HprofError::UnsupportedVersion`] — unrecognised
    ///   hprof version string.
    /// - [`HprofError::TruncatedRecord`] — file header is
    ///   truncated.
    pub fn from_path_with_progress(
        path: &Path,
        observer: &mut dyn ParseProgressObserver,
        budget: MemoryBudget,
        thread_field_spec: &crate::ThreadFieldSpec,
    ) -> Result<Self, HprofError> {
        let mmap = open_readonly(path)?;
        let header = parse_header(&mmap)?;
        let records_start = header.records_start;
        let mut notifier = ProgressNotifier::new(observer);
        let result = run_first_pass(
            &mmap[records_start..],
            header.id_size,
            records_start as u64,
            &mut notifier,
            budget,
            thread_field_spec,
        );
        Ok(Self {
            mmap,
            header,
            index: result.index,
            stats: IndexStats {
                warnings: result.warnings,
                records_attempted: result.records_attempted,
                records_indexed: result.records_indexed,
                has_heap_parse_anomalies: result.has_heap_parse_anomalies,
            },
            segment_filters: result.segment_filters,
            records_start,
            heap_record_ranges: result.heap_record_ranges,
            entry_points: result.entry_points,
            budget,
        })
    }

    /// Returns the resolved [`MemoryBudget`] this file was indexed under.
    ///
    /// Exposed so a consumer that resolves the budget itself (the engine sizes
    /// its object cache from the same number) can assert both ends agree.
    pub fn budget(&self) -> MemoryBudget {
        self.budget
    }

    /// Opens `path` and indexes it without progress.
    ///
    /// Convenience wrapper around
    /// [`HprofFile::from_path_with_progress`].
    ///
    /// ## Errors
    /// - [`HprofError::MmapFailed`] — file not found or
    ///   OS mapping failed.
    /// - [`HprofError::UnsupportedVersion`] — unrecognised
    ///   hprof version string.
    /// - [`HprofError::TruncatedRecord`] — file header is
    ///   truncated.
    pub fn from_path(path: &Path) -> Result<Self, HprofError> {
        Self::from_path_with_progress(
            path,
            &mut NullProgressObserver,
            MemoryBudget::Unlimited,
            &crate::ThreadFieldSpec::default(),
        )
    }

    /// Returns the raw bytes of the records section (immediately after the
    /// file header).
    pub fn records_bytes(&self) -> &[u8] {
        &self.mmap[self.records_start..]
    }

    /// Resolves a [`HprofStringRef`] into an owned `String` by reading
    /// the content bytes directly from the mmap.
    ///
    /// The offset in `sref` is relative to the records section start.
    /// Invalid UTF-8 bytes are replaced with `\u{FFFD}`.
    pub fn resolve_string(&self, sref: &crate::HprofStringRef) -> String {
        sref.resolve_lossy(&self.mmap[self.records_start..])
    }

    /// Returns the ID width declared in the file header (`4` or `8` bytes).
    pub fn id_size(&self) -> crate::IdSize {
        self.header.id_size
    }

    /// See [`scan_window`]; uses this file's entry points.
    pub(crate) fn scan_window_for(
        &self,
        segment_index: usize,
        payload_start: u64,
        payload_end: u64,
    ) -> Option<(u64, u64)> {
        scan_window(
            &self.entry_points,
            segment_index,
            payload_start,
            payload_end,
        )
    }
}

/// Byte window `[start, end)` to scan for an object whose tag
/// lies in candidate segment `segment_index`, within a heap
/// record payload `[payload_start, payload_end)`.
///
/// `None` when the payload does not overlap the segment's
/// 64 MiB window, or nothing is left to scan. The start is the
/// segment's entry point when it lies past `payload_start`;
/// both are tag positions, so the scan never starts
/// mid-record. A segment with no entry point falls back to
/// `payload_start` — in practice unreachable, since a filter
/// for window N implies a tag in window N, which implies an
/// entry point for N (same extraction pass) — never to the raw
/// window boundary, which may sit mid-record. The end is
/// always `payload_end`: a record whose tag lies in the window
/// may extend past the boundary, and clamping would truncate
/// it and lose the object. `entry_points` must be sorted by
/// `segment_index`.
///
/// # Returns
/// `Option<(u64, u64)>` — absolute start and end offsets.
fn scan_window(
    entry_points: &[SegmentEntryPoint],
    segment_index: usize,
    payload_start: u64,
    payload_end: u64,
) -> Option<(u64, u64)> {
    let seg_start = segment_index as u64 * SEGMENT_SIZE as u64;
    let seg_end = seg_start + SEGMENT_SIZE as u64;
    if payload_start >= seg_end || payload_end <= seg_start {
        return None;
    }
    let start = match entry_points.binary_search_by_key(&segment_index, |ep| ep.segment_index) {
        Ok(i) => payload_start.max(entry_points[i].scan_offset as u64),
        Err(_) => payload_start,
    };
    if start >= payload_end {
        return None;
    }
    Some((start, payload_end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::first_pass::offset_lookup::SegmentEntryPoint;
    use crate::indexer::segment::SEGMENT_SIZE;
    use std::io::Write;

    #[test]
    fn scan_window_starts_at_entry_point_and_ends_at_payload_end() {
        let seg2 = 2 * SEGMENT_SIZE as u64;
        let eps = vec![
            SegmentEntryPoint {
                segment_index: 0,
                scan_offset: 4,
            },
            SegmentEntryPoint {
                segment_index: 2,
                scan_offset: (seg2 + 40) as usize,
            },
        ];
        let payload_end = seg2 + 500;
        // Window 2: entry point wins over the window base; the end
        // stays payload_end — a record may straddle the boundary.
        assert_eq!(
            scan_window(&eps, 2, 100, payload_end),
            Some((seg2 + 40, payload_end))
        );
        // Window 0: its entry point (4) is before payload_start.
        assert_eq!(
            scan_window(&eps, 0, 100, payload_end),
            Some((100, payload_end))
        );
        // Window 1 has no entry point: fall back to payload_start
        // (tag-aligned), never to the raw window boundary.
        assert_eq!(
            scan_window(&eps, 1, 100, payload_end),
            Some((100, payload_end))
        );
        // No overlap: the payload ends before window 3 starts.
        assert_eq!(scan_window(&eps, 3, 100, payload_end), None);
        // Entry point at or past payload_end: nothing to scan.
        assert_eq!(scan_window(&eps, 2, 100, seg2 + 10), None);
    }

    /// Writes a header-only hprof file and returns the temp file holding it.
    fn header_only_file() -> tempfile::NamedTempFile {
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b"JAVA PROFILE 1.0.2\0");
        bytes.extend_from_slice(&8u32.to_be_bytes());
        bytes.extend_from_slice(&0u64.to_be_bytes());
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        tmp
    }

    #[test]
    fn budget_reports_the_value_the_file_was_indexed_under() {
        let tmp = header_only_file();
        let hfile = HprofFile::from_path_with_progress(
            tmp.path(),
            &mut hprof_api::NullProgressObserver,
            MemoryBudget::from_bytes(64_000),
            &crate::ThreadFieldSpec::default(),
        )
        .unwrap();
        assert_eq!(hfile.budget(), MemoryBudget::from_bytes(64_000));
    }

    #[test]
    fn budget_is_unlimited_for_from_path() {
        let tmp = header_only_file();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        assert_eq!(hfile.budget(), MemoryBudget::Unlimited);
    }

    #[test]
    fn from_path_non_existent_returns_mmap_failed() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let missing_path = tmp.path().to_path_buf();
        drop(tmp);
        let result = HprofFile::from_path(&missing_path);
        assert!(matches!(result, Err(HprofError::MmapFailed(_))));
    }

    #[test]
    fn from_path_truncated_record_returns_partial_with_warning() {
        // Valid header + incomplete record (tag only, missing time_offset+length)
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b"JAVA PROFILE 1.0.2\0");
        bytes.extend_from_slice(&8u32.to_be_bytes());
        bytes.extend_from_slice(&0u64.to_be_bytes());
        bytes.push(0x01); // tag byte only — truncated mid-header

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let hfile = HprofFile::from_path(tmp.path()).unwrap(); // Ok, not Err
        assert!(!hfile.stats.warnings.is_empty());
        assert!(hfile.index.strings.is_empty());
    }

    #[test]
    fn from_path_with_progress_on_valid_file_calls_observer() {
        use hprof_api::ParseProgressObserver;

        struct CountingObserver {
            call_count: usize,
            last_offset: Option<u64>,
        }
        impl ParseProgressObserver for CountingObserver {
            fn on_bytes_scanned(&mut self, position: u64) {
                self.call_count += 1;
                self.last_offset = Some(position);
            }
            fn on_segment_completed(&mut self, _done: usize, _total: usize) {}
            fn on_names_resolved(&mut self, _done: usize, _total: usize) {}
        }

        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b"JAVA PROFILE 1.0.2\0");
        bytes.extend_from_slice(&8u32.to_be_bytes());
        bytes.extend_from_slice(&0u64.to_be_bytes());
        bytes.push(0x01); // tag
        bytes.extend_from_slice(&0u32.to_be_bytes());
        let id_bytes = 1u64.to_be_bytes();
        bytes.extend_from_slice(&(id_bytes.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&id_bytes);

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let mut obs = CountingObserver {
            call_count: 0,
            last_offset: None,
        };
        HprofFile::from_path_with_progress(
            tmp.path(),
            &mut obs,
            MemoryBudget::Unlimited,
            &crate::ThreadFieldSpec::default(),
        )
        .unwrap();
        assert!(obs.call_count >= 1, "observer must be called at least once");
        assert_eq!(
            obs.last_offset,
            Some(bytes.len() as u64),
            "should report the absolute file offset"
        );
    }

    #[test]
    fn from_path_on_valid_file_compiles_and_succeeds() {
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b"JAVA PROFILE 1.0.2\0");
        bytes.extend_from_slice(&8u32.to_be_bytes());
        bytes.extend_from_slice(&0u64.to_be_bytes());

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let result = HprofFile::from_path(tmp.path());
        assert!(result.is_ok(), "from_path must succeed with no-op callback");
    }

    #[test]
    fn from_path_valid_file_parses_header() {
        use crate::HprofVersion;
        use crate::format::IdSize;

        // Build a minimal valid hprof file (header only, no records)
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b"JAVA PROFILE 1.0.2\0");
        bytes.extend_from_slice(&8u32.to_be_bytes()); // id_size
        bytes.extend_from_slice(&0u64.to_be_bytes()); // timestamp

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        assert_eq!(hfile.header.version, HprofVersion::V1_0_2);
        assert_eq!(hfile.header.id_size, IdSize::Eight);
        assert!(hfile.index.strings.is_empty());
        assert!(hfile.stats.warnings.is_empty());
        assert_eq!(hfile.stats.records_attempted, 0);
        assert_eq!(hfile.stats.records_indexed, 0);
    }
}

#[cfg(all(test, feature = "test-utils"))]
mod builder_tests {
    use super::*;
    use crate::test_utils::HprofTestBuilder;
    use std::io::Write;

    #[test]
    fn hprof_file_has_records_start_field_and_records_bytes() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "x")
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        // records_start must be > 0 (past the header)
        assert!(hfile.records_start > 0);
        // records_bytes() slice must be shorter than the full mmap
        // (it excludes the header)
        assert!(hfile.records_bytes().len() < bytes.len());
    }

    #[test]
    fn heap_record_ranges_populated_for_instance_dump() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xDEAD, 0, 100, &[1, 2, 3, 4])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        assert_eq!(hfile.heap_record_ranges.len(), 1);
    }

    #[test]
    fn from_path_with_instance_produces_one_segment_filter() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xDEAD, 0, 100, &[])
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        assert_eq!(hfile.segment_filters.len(), 1);
    }

    #[test]
    fn from_path_with_string_record_indexed() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(99, "thread-main")
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        assert_eq!(hfile.index.strings.len(), 1);
        let sref = &hfile.index.strings[&99];
        assert_eq!(hfile.resolve_string(sref), "thread-main");
        assert!(hfile.stats.warnings.is_empty());
        assert_eq!(hfile.stats.records_attempted, 1);
        assert_eq!(hfile.stats.records_indexed, 1);
    }

    #[test]
    fn from_path_preloads_field_name_cache_with_specific_string_id_mapping() {
        let name_string_id = 101u64;
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(name_string_id, "count")
            .add_string(102, "com/example/Foo")
            .add_class(1, 0x100, 0, 102)
            .add_class_dump(0x100, 0, 4, &[(name_string_id, 10u8)])
            .add_instance(0x200, 0, 0x100, &42i32.to_be_bytes())
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let hfile = HprofFile::from_path(tmp.path()).unwrap();

        assert!(
            hfile.index.field_names.contains_key(&name_string_id),
            "field_names must contain specific field name string id"
        );
        assert_eq!(
            hfile
                .index
                .field_names
                .get(&name_string_id)
                .map(String::as_str),
            Some("count")
        );
    }

    #[test]
    fn partial_class_dump_surfaces_warning_and_partial_flag() {
        let mut payload = Vec::new();
        payload.push(0x20); // CLASS_DUMP
        payload.extend_from_slice(&0x100u64.to_be_bytes()); // class_object_id
        payload.extend_from_slice(&0u32.to_be_bytes()); // stack_trace_serial
        payload.extend_from_slice(&0u64.to_be_bytes()); // super_class_id
        for _ in 0..5 {
            payload.extend_from_slice(&0u64.to_be_bytes());
        }
        payload.extend_from_slice(&16u32.to_be_bytes()); // instance_size
        payload.extend_from_slice(&0u16.to_be_bytes()); // cp_count
        payload.extend_from_slice(&1u16.to_be_bytes()); // static_count
        payload.extend_from_slice(&0x200u64.to_be_bytes()); // static field name_string_id
        payload.push(0x03); // unknown static type => partial parse

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_raw_heap_segment(&payload)
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        let info = hfile
            .index
            .class_dumps
            .get(&0x100)
            .expect("class dump must be indexed");
        assert!(info.partial, "class dump must be marked partial");
        assert!(
            hfile.stats.warnings.iter().any(|w| matches!(
                w,
                crate::warning::ParseWarning::PartialClassDump { class_object_id, .. }
                    if *class_object_id == 0x100
            )),
            "partial class dump warning must be surfaced"
        );
    }
}
