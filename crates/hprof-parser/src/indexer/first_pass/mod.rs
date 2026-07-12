//! Single-pass indexing over hprof record bytes,
//! building an [`IndexResult`].
//!
//! [`run_first_pass`] iterates over every record in
//! `data` (a slice starting immediately after the file
//! header), parsing known record types into the index
//! and collecting any non-fatal errors as warnings.
//! The function is infallible — it always returns an
//! [`IndexResult`].
//!
//! For files with >= 32 MB of heap segment data, heap
//! extraction is parallelised via rayon.
//!
//! Progress is reported via [`ProgressNotifier`]:
//! absolute byte offsets during the record scan
//! (throttled), segment completion counts during heap
//! extraction, and done/total for name resolution.

#[cfg(feature = "test-utils")]
use hprof_api::MemorySize;
use hprof_api::{MemoryBudget, ProgressNotifier};
use rustc_hash::FxHashSet;

use crate::ClassDumpInfo;
use crate::format::IdSize;
#[cfg(feature = "test-utils")]
use crate::indexer::DiagnosticInfo;
use crate::indexer::HeapRecordRange;
use crate::indexer::IndexResult;
use crate::indexer::precise::PreciseIndex;
use crate::indexer::segment::SegmentFilterBuilder;
use crate::warning::{ParseWarning, WarningSink};

/// `GC_ROOT_JAVA_FRAME` sub-record: links a heap object
/// to a specific frame in a thread's stack trace.
#[derive(Debug)]
pub(super) struct RawFrameRoot {
    pub(super) object_id: u64,
    pub(super) thread_serial: u32,
    pub(super) frame_number: i32,
}

/// `ROOT_THREAD_OBJ` sub-record: links a heap object to
/// a thread serial number.
#[derive(Debug)]
pub(super) struct RawThreadObject {
    pub(super) object_id: u64,
    pub(super) thread_serial: u32,
}

/// Object ID at a data offset, used for segment filter
/// construction.
#[derive(Debug)]
pub(super) struct FilterEntry {
    pub(super) data_offset: usize,
    pub(super) object_id: u64,
}

/// A `CLASS_DUMP` sub-record paired with its class
/// object ID.
#[derive(Debug)]
pub(super) struct ClassDumpEntry {
    pub(super) class_object_id: u64,
    pub(super) info: ClassDumpInfo,
}

mod heap_extraction;
mod hprof_primitives;
pub(crate) mod offset_lookup;
mod record_scan;
mod thread_resolution;

#[cfg(test)]
mod tests;

/// Output of the record scanning phase.
pub(super) struct RecordScanOutput {
    pub(super) index: PreciseIndex,
    pub(super) heap_record_ranges: Vec<HeapRecordRange>,
    pub(super) warnings: WarningSink,
    pub(super) records_attempted: u64,
    pub(super) records_indexed: u64,
}

/// Output of the heap extraction phase.
pub(super) struct HeapExtractionOutput {
    pub(super) seg_builder: SegmentFilterBuilder,
    pub(super) segment_entry_points: Vec<offset_lookup::SegmentEntryPoint>,
    pub(super) raw_frame_roots: Vec<RawFrameRoot>,
    pub(super) raw_thread_objects: Vec<RawThreadObject>,
    pub(super) class_dumps: Vec<ClassDumpEntry>,
    pub(super) warnings: WarningSink,
    /// `true` when at least one heap segment had
    /// unrecognised or truncated sub-tags.
    pub(super) has_heap_parse_anomalies: bool,
}

/// Output of the thread resolution phase.
pub(super) struct ResolveOutput {
    pub(super) warnings: WarningSink,
    #[cfg(feature = "test-utils")]
    pub(super) filter_lookup_ms: u64,
}

/// Resolves all unique field `name_string_id` values from
/// every `ClassDumpInfo` (instance and static fields) into
/// `index.field_names`.
///
/// Called once after heap extraction completes, when all
/// `class_dumps` entries are fully populated. Missing
/// string IDs are collected as warnings.
fn preload_field_names(index: &mut PreciseIndex, data: &[u8], sink: &mut WarningSink) {
    let mut field_name_ids = FxHashSet::default();
    for class_dump in index.class_dumps.values() {
        for field in &class_dump.instance_fields {
            field_name_ids.insert(field.name_string_id);
        }
        for field in &class_dump.static_fields {
            field_name_ids.insert(field.name_string_id);
        }
    }

    index.field_names.reserve(field_name_ids.len());

    let mut resolved_names = Vec::with_capacity(field_name_ids.len());
    let mut missing_name_ids = Vec::new();
    let mut oob_name_ids = Vec::new();
    {
        let strings = &index.strings;
        for name_string_id in field_name_ids {
            match strings.get(&name_string_id) {
                Some(sref) => match sref.resolve(data) {
                    Some(name) => resolved_names.push((name_string_id, name)),
                    None => oob_name_ids.push(name_string_id),
                },
                None => missing_name_ids.push(name_string_id),
            }
        }
    }

    for name_string_id in missing_name_ids {
        sink.push(ParseWarning::MissingFieldNameString { name_string_id });
    }

    for string_id in oob_name_ids {
        sink.push(ParseWarning::OutOfBoundsString { string_id });
    }

    for (name_string_id, name) in resolved_names {
        index.field_names.insert(name_string_id, name);
    }

    #[cfg(feature = "dev-profiling")]
    {
        let field_names_heap_bytes = field_names_heap_bytes(index);
        tracing::info!(
            field_names_entries = index.field_names.len(),
            field_names_heap_bytes,
            "first-pass preloaded field_names cache"
        );
    }
}

/// Resolves each `LOAD_CLASS` class name from `index.classes`
/// against the now-complete `index.strings`, filling
/// `class_names_by_id`. Runs at the same phase point as
/// [`preload_field_names`], so a STRING emitted after its
/// LOAD_CLASS still resolves (PAR-16). Binary JVM names are
/// normalised to dot notation. Absent or out-of-bounds string
/// ids yield an empty name plus a typed warning.
fn preload_class_names(index: &mut PreciseIndex, data: &[u8], sink: &mut WarningSink) {
    let classes: Vec<(u64, u64)> = index
        .classes
        .values()
        .map(|c| (c.class_object_id, c.class_name_string_id))
        .collect();
    for (class_object_id, name_string_id) in classes {
        let name = match index.strings.get(&name_string_id) {
            Some(sref) => match sref.resolve(data) {
                Some(raw) => raw.replace('/', "."),
                None => {
                    sink.push(ParseWarning::OutOfBoundsString {
                        string_id: name_string_id,
                    });
                    String::new()
                }
            },
            None => {
                sink.push(ParseWarning::MissingClassNameString {
                    class_object_id,
                    name_string_id,
                });
                String::new()
            }
        };
        index.class_names_by_id.insert(class_object_id, name);
    }
}

#[cfg(feature = "dev-profiling")]
fn field_names_heap_bytes(index: &PreciseIndex) -> usize {
    hprof_api::fxhashmap_memory_size::<u64, String>(index.field_names.capacity())
        + index
            .field_names
            .values()
            .map(|s| s.capacity())
            .sum::<usize>()
}

/// Scans all records in `data` and returns a populated
/// [`IndexResult`].
///
/// Non-fatal errors (corrupted payloads, size
/// mismatches) are collected in
/// [`IndexResult::warnings`]. Fatal truncations
/// (mid-header EOF, payload window exceeds file) stop
/// iteration and are also recorded as warnings.
///
/// Progress is reported via the [`ProgressNotifier`]:
/// - `bytes_scanned` during sequential record scan
/// - `segment_completed` during heap extraction
/// - `phase_changed` at filter build and each thread
///   resolution round
///
/// ## Parameters
/// - `data`: raw bytes starting at the first record
///   (immediately after the hprof file header).
/// - `id_size`: byte width of object IDs, taken from
///   the hprof file header (4 or 8).
/// - `base_offset`: absolute file offset of `data[0]`
///   (i.e. `records_start`), added to relative scan
///   positions before reporting.
/// - `notifier`: progress observer wrapper.
/// - `budget`: memory budget for chunked heap
///   extraction.
/// - `thread_field_spec`: JDK thread-field vocabulary the
///   resolution rounds match against (PAR-09).
pub fn run_first_pass(
    data: &[u8],
    id_size: IdSize,
    base_offset: u64,
    notifier: &mut ProgressNotifier,
    budget: MemoryBudget,
    thread_field_spec: &crate::ThreadFieldSpec,
) -> IndexResult {
    #[cfg(feature = "dev-profiling")]
    let _first_pass_span = tracing::info_span!("first_pass").entered();

    // Phase 1: Record scanning
    let scan = record_scan::scan_records(data, id_size, base_offset, notifier);

    // Phase 2: Heap extraction
    let extraction =
        heap_extraction::extract_all(data, id_size, &scan.heap_record_ranges, budget, notifier);

    // Assemble index
    let mut index = scan.index;
    for entry in extraction.class_dumps {
        index.class_dumps.insert(entry.class_object_id, entry.info);
    }

    // Merge warnings via per-category-capped sink
    let mut sink = WarningSink::default();
    sink.merge(scan.warnings);
    sink.merge(extraction.warnings);

    // Phase 3: Preload field names
    preload_field_names(&mut index, data, &mut sink);
    preload_class_names(&mut index, data, &mut sink);

    // Build segment filters
    notifier.phase_changed("Building segment filters\u{2026}");
    let (filters, filter_warnings) = {
        #[cfg(feature = "dev-profiling")]
        let _seg_filter_span = tracing::info_span!("segment_filter_build").entered();
        extraction.seg_builder.finish()
    };
    sink.extend(filter_warnings);
    let mut entry_points = extraction.segment_entry_points;
    entry_points.sort_unstable_by_key(|ep| ep.segment_index);

    // Phase 4: Thread resolution
    let resolve_ctx = thread_resolution::ResolveCtx {
        data,
        id_size,
        heap_record_ranges: &scan.heap_record_ranges,
        filters: &filters,
        entry_points: &entry_points,
        thread_field_spec,
    };
    let resolve = thread_resolution::resolve_all(
        &resolve_ctx,
        &mut index,
        extraction.raw_frame_roots,
        extraction.raw_thread_objects,
        notifier,
    );
    sink.merge(resolve.warnings);

    let (warnings, main_suppressed) = sink.into_parts();

    // Build result
    let mut result = IndexResult {
        index,
        warnings,
        records_attempted: scan.records_attempted,
        records_indexed: scan.records_indexed,
        segment_filters: filters,
        heap_record_ranges: scan.heap_record_ranges,
        has_heap_parse_anomalies: extraction.has_heap_parse_anomalies,
        #[cfg(feature = "test-utils")]
        diagnostics: DiagnosticInfo {
            entry_point_count: entry_points.len(),
            filter_lookup_ms: resolve.filter_lookup_ms,
            precise_index_heap_bytes: 0,
        },
        entry_points,
    };

    #[cfg(feature = "test-utils")]
    {
        result.diagnostics.precise_index_heap_bytes = result.index.memory_size();
    }

    crate::indexer::validation::validate_index(&mut result);

    if main_suppressed > 0 {
        result.warnings.push(ParseWarning::WarningsSuppressed {
            count: main_suppressed,
        });
    }

    result
}
