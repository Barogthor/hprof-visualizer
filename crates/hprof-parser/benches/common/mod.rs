//! Shared helpers for the parser benchmarks and the `scan_speed` example.
//!
//! Two responsibilities:
//! - resolving the dump named by `HPROF_BENCH_FILE`;
//! - the header-only scan passes ([`scan_top_level`], [`count_sub_records`]),
//!   which walk a dump without decoding payloads.
//!
//! The scan passes are shared rather than duplicated because two targets need
//! them: the criterion bench (`benches/scan_speed.rs`, in-RAM dumps) and the
//! example (`examples/scan_speed.rs`, dumps larger than RAM). The example pulls
//! this module in with `#[path]`.

// Each target compiles the whole module but uses only the part it needs:
// `first_pass` takes the loader, `scan_speed` takes the loader and the passes.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use hprof_parser::indexer::HeapRecordRange;
use hprof_parser::{HeapSubRecordIter, IdSize, RecordReader, RecordTag, parse_header};

/// A dump loaded into memory, positioned at its records section.
pub struct BenchDump {
    /// Whole file contents.
    pub data: Vec<u8>,
    /// Byte offset of the first record, past the header.
    pub records_start: usize,
    /// Object ID width declared by the header.
    pub id_size: IdSize,
}

impl BenchDump {
    /// Returns the records section, i.e. everything past the file header.
    pub fn records(&self) -> &[u8] {
        &self.data[self.records_start..]
    }
}

/// Loads the dump named by `HPROF_BENCH_FILE`.
///
/// # Returns
/// - `Some(BenchDump)` — the env var is set and the file parsed.
/// - `None` — the env var is unset; callers skip the benchmark.
///
/// # Panics
/// If the file cannot be read or its header is not a valid hprof header.
pub fn load_bench_file() -> Option<BenchDump> {
    let path = bench_file_path()?;
    let data = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("failed to read HPROF_BENCH_FILE ({}): {e}", path.display()));
    let header = parse_header(&data).expect("invalid hprof header");
    Some(BenchDump {
        data,
        records_start: header.records_start,
        id_size: header.id_size,
    })
}

/// Resolves `HPROF_BENCH_FILE`, treating a relative path as workspace-relative.
fn bench_file_path() -> Option<PathBuf> {
    let raw = match std::env::var("HPROF_BENCH_FILE") {
        Ok(v) => PathBuf::from(v),
        Err(_) => {
            eprintln!("HPROF_BENCH_FILE not set, skipping benchmarks");
            return None;
        }
    };
    if raw.is_relative() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root");
        return Some(workspace.join(raw));
    }
    Some(raw)
}

/// Outcome of the top-level scan pass.
pub struct TopLevelScan {
    /// Number of top-level records walked.
    pub records: u64,
    /// Location of every `HEAP_DUMP` and `HEAP_DUMP_SEGMENT` payload.
    pub heap_ranges: Vec<HeapRecordRange>,
    /// Total bytes covered by those payloads.
    pub heap_bytes: u64,
}

/// Walks every top-level record, reading only its 9-byte header and skipping
/// the payload. Collects the heap segment ranges as a by-product.
///
/// # Parameters
/// - `records: &[u8]` — the records section (past the file header).
/// - `id_size: IdSize` — object ID width from the header.
///
/// Stops at the first truncated record, as the first pass does.
pub fn scan_top_level(records: &[u8], id_size: IdSize) -> TopLevelScan {
    let mut reader = RecordReader::new(records, id_size);
    let mut scan = TopLevelScan {
        records: 0,
        heap_ranges: Vec::new(),
        heap_bytes: 0,
    };
    while let Some(header) = reader.parse_record_header() {
        let tag = RecordTag::from(header.tag);
        if matches!(tag, RecordTag::HeapDump | RecordTag::HeapDumpSegment) {
            scan.heap_ranges.push(HeapRecordRange {
                payload_start: reader.position(),
                payload_length: header.length as u64,
            });
            scan.heap_bytes += header.length as u64;
        }
        if !reader.skip_record(&header) {
            break;
        }
        scan.records += 1;
    }
    scan
}

/// Walks the sub-records of every heap range, decoding each one and discarding
/// it. Returns the total sub-record count.
///
/// A range whose window overflows or exceeds `records` is skipped, never
/// panics (see the [`HeapRecordRange`] invariant).
pub fn count_sub_records(records: &[u8], ranges: &[HeapRecordRange], id_size: IdSize) -> u64 {
    ranges
        .iter()
        .filter_map(|range| segment_slice(records, range))
        .map(|segment| HeapSubRecordIter::new(segment, id_size).count() as u64)
        .sum()
}

/// Returns the byte window of `range` within `records`, or `None` when it
/// overflows or runs past the end.
fn segment_slice<'a>(records: &'a [u8], range: &HeapRecordRange) -> Option<&'a [u8]> {
    let start = usize::try_from(range.payload_start).ok()?;
    let length = usize::try_from(range.payload_length).ok()?;
    let end = start.checked_add(length)?;
    records.get(start..end)
}
