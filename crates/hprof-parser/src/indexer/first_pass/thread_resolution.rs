//! Thread synthesis, GC root correlation, and
//! filter-based transitive offset resolution.

use std::collections::HashSet;
#[cfg(feature = "test-utils")]
use std::time::Instant;

use rustc_hash::FxHashMap;

use hprof_api::ProgressNotifier;

use super::offset_lookup::{SegmentEntryPoint, batch_lookup_by_filter};
use super::{RawFrameRoot, RawThreadObject, ResolveOutput};
use crate::HprofThread;
use crate::format::IdSize;
use crate::indexer::HeapRecordRange;
use crate::indexer::precise::PreciseIndex;
use crate::indexer::segment::SegmentFilter;
use crate::java_types::PRIM_TYPE_OBJECT_REF;
use crate::java_types::value_byte_size;
use crate::reader::{InstanceDumpBody, RecordReader};
use crate::tags::HeapSubTag;
use crate::warning::{ParseWarning, WarningSink};

/// An object-reference field extracted by name from
/// an instance's field data.
struct ObjRef {
    field_name: String,
    ref_id: u64,
}

/// Synthesises thread entries from STACK_TRACE records
/// when the file has no START_THREAD (0x06).
fn synthesise_threads(index: &mut PreciseIndex) {
    let traces: Vec<_> = index
        .stack_traces
        .values()
        .filter(|t| t.thread_serial > 0)
        .map(|t| (t.thread_serial, t.stack_trace_serial))
        .collect();
    for (thread_serial, stack_trace_serial) in traces {
        index.threads.entry(thread_serial).or_insert(HprofThread {
            thread_serial,
            object_id: 0,
            stack_trace_serial,
            name_string_id: 0,
            group_name_string_id: 0,
            group_parent_name_string_id: 0,
        });
    }
}

/// Populates `thread_object_ids` from ROOT_THREAD_OBJ
/// sub-records and patches synthetic thread `object_id`.
fn populate_thread_object_ids(index: &mut PreciseIndex, raw_thread_objects: Vec<RawThreadObject>) {
    for rto in raw_thread_objects {
        index
            .thread_object_ids
            .insert(rto.thread_serial, rto.object_id);
        if let Some(thread) = index.threads.get_mut(&rto.thread_serial)
            && thread.object_id == 0
        {
            thread.object_id = rto.object_id;
        }
    }
}

/// Correlates GC_ROOT_JAVA_FRAME roots with stack
/// frames.
fn correlate_frame_roots(index: &mut PreciseIndex, raw_frame_roots: Vec<RawFrameRoot>) {
    for root in raw_frame_roots {
        if root.frame_number < 0 {
            continue;
        }
        let Some(thread) = index.threads.get(&root.thread_serial) else {
            continue;
        };
        let Some(trace) = index.stack_traces.get(&thread.stack_trace_serial) else {
            continue;
        };
        let Some(&frame_id) = trace.frame_ids.get(root.frame_number as usize) else {
            continue;
        };
        index
            .java_frame_roots
            .entry(frame_id)
            .or_default()
            .push(root.object_id);
    }
}

/// Immutable context for batched filter lookups,
/// grouping the read-only parameters shared across
/// multiple resolution rounds.
struct LookupCtx<'a> {
    data: &'a [u8],
    id_size: IdSize,
    heap_record_ranges: &'a [HeapRecordRange],
    filters: &'a [SegmentFilter],
    entry_points: &'a [SegmentEntryPoint],
}

/// Runs one batch filter lookup round: emits the phase
/// label, resolves `ids`, merges warnings, inserts
/// found offsets into `instance_offsets`, and returns
/// the raw lookup map and any warnings.
fn run_batch_round(
    ctx: &LookupCtx,
    index: &mut PreciseIndex,
    ids: &HashSet<u64>,
    notifier: &mut ProgressNotifier,
    phase: &str,
) -> (FxHashMap<u64, u64>, Vec<ParseWarning>) {
    notifier.phase_changed(phase);
    let (found, warns) = batch_lookup_by_filter(
        ctx.filters,
        ctx.entry_points,
        ctx.data,
        ctx.id_size,
        ids,
        ctx.heap_record_ranges,
    );
    for (&id, &offset) in &found {
        index.instance_offsets.insert(id, offset);
    }
    (found, warns)
}

/// Read-only inputs for [`resolve_all`].
pub(super) struct ResolveCtx<'a> {
    pub data: &'a [u8],
    pub id_size: IdSize,
    pub heap_record_ranges: &'a [HeapRecordRange],
    pub filters: &'a [SegmentFilter],
    pub entry_points: &'a [SegmentEntryPoint],
    pub thread_field_spec: &'a crate::ThreadFieldSpec,
}

/// Synthesises threads, correlates GC roots, and
/// resolves transitive offsets via batched filter
/// lookups.
pub(super) fn resolve_all(
    ctx: &ResolveCtx<'_>,
    index: &mut PreciseIndex,
    raw_frame_roots: Vec<RawFrameRoot>,
    raw_thread_objects: Vec<RawThreadObject>,
    notifier: &mut ProgressNotifier,
) -> ResolveOutput {
    #[cfg(feature = "dev-profiling")]
    let _thread_cache_span = tracing::info_span!("thread_cache_build").entered();

    synthesise_threads(index);
    populate_thread_object_ids(index, raw_thread_objects);
    correlate_frame_roots(index, raw_frame_roots);

    let lookup = LookupCtx {
        data: ctx.data,
        id_size: ctx.id_size,
        heap_record_ranges: ctx.heap_record_ranges,
        filters: ctx.filters,
        entry_points: ctx.entry_points,
    };

    let mut warnings = WarningSink::default();

    #[cfg(feature = "test-utils")]
    let t0 = Instant::now();

    let thread_ids: HashSet<u64> = index.thread_object_ids.values().copied().collect();

    if !thread_ids.is_empty() {
        // Round 0: locate thread object instances.
        let (found0, w0) = run_batch_round(
            &lookup,
            index,
            &thread_ids,
            notifier,
            "Resolving threads (round 1/3)\u{2026}",
        );
        warnings.extend(w0);

        let name_fields = ctx.thread_field_spec.name_fields_refs();
        let value_fields = ctx.thread_field_spec.value_fields_refs();

        // Round 1: collect name/holder refs from round-0 instances only.
        let mut round1_ids: HashSet<u64> = HashSet::new();
        let mut name_ref_ids: HashSet<u64> = HashSet::new();
        let mut any_name_ref = false;
        for &offset in found0.values() {
            let Some(inst) = read_raw_instance_at(ctx.data, offset, ctx.id_size) else {
                continue;
            };
            for r in extract_obj_refs(
                inst.field_data,
                inst.class_object_id,
                &name_fields,
                index,
                ctx.id_size,
            ) {
                any_name_ref = true;
                if !index.instance_offsets.contains(&r.ref_id) {
                    round1_ids.insert(r.ref_id);
                    if name_fields.first() == Some(&r.field_name.as_str()) {
                        name_ref_ids.insert(r.ref_id);
                    }
                }
            }
        }
        if !found0.is_empty() && !any_name_ref {
            warnings.push(ParseWarning::NoThreadFieldMatch {
                round: 1,
                fields: name_fields.join(", "),
            });
        }

        if !round1_ids.is_empty() {
            let (found1, w1) = run_batch_round(
                &lookup,
                index,
                &round1_ids,
                notifier,
                "Resolving threads (round 2/3)\u{2026}",
            );
            warnings.extend(w1);

            // Round 2: collect value refs from String
            // instances.
            let mut round2_ids: HashSet<u64> = HashSet::new();
            let mut any_value_ref = false;
            for id in &name_ref_ids {
                let Some(&str_offset) = found1.get(id) else {
                    continue;
                };
                let Some(str_inst) = read_raw_instance_at(ctx.data, str_offset, ctx.id_size) else {
                    continue;
                };
                for r in extract_obj_refs(
                    str_inst.field_data,
                    str_inst.class_object_id,
                    &value_fields,
                    index,
                    ctx.id_size,
                ) {
                    any_value_ref = true;
                    if !index.instance_offsets.contains(&r.ref_id) {
                        round2_ids.insert(r.ref_id);
                    }
                }
            }
            if !name_ref_ids.is_empty() && !any_value_ref {
                warnings.push(ParseWarning::NoThreadFieldMatch {
                    round: 2,
                    fields: value_fields.join(", "),
                });
            }

            if !round2_ids.is_empty() {
                let (_, w2) = run_batch_round(
                    &lookup,
                    index,
                    &round2_ids,
                    notifier,
                    "Resolving threads (round 3/3)\
                     \u{2026}",
                );
                warnings.extend(w2);
            }
        }
    }

    ResolveOutput {
        warnings,
        #[cfg(feature = "test-utils")]
        filter_lookup_ms: t0.elapsed().as_millis() as u64,
    }
}

/// Reads an `INSTANCE_DUMP` sub-record at `offset` in
/// `data`.
fn read_raw_instance_at<'a>(
    data: &'a [u8],
    offset: u64,
    id_size: IdSize,
) -> Option<InstanceDumpBody<'a>> {
    let start = offset as usize;
    if start >= data.len() {
        return None;
    }
    let slice = &data[start..];
    let mut reader = RecordReader::new(slice, id_size);
    if HeapSubTag::from(reader.read_u8()?) != HeapSubTag::InstanceDump {
        return None;
    }
    reader.parse_instance_dump_body()
}

/// Extracts `ObjectRef` (type 2) field values by name
/// from raw instance field data.
fn extract_obj_refs(
    field_data: &[u8],
    class_object_id: u64,
    target_names: &[&str],
    index: &PreciseIndex,
    id_size: IdSize,
) -> Vec<ObjRef> {
    let mut chain: Vec<u64> = Vec::new();
    let mut visited = HashSet::new();
    let mut current = class_object_id;
    loop {
        if !visited.insert(current) {
            break;
        }
        let Some(info) = index.class_dumps.get(&current) else {
            break;
        };
        chain.push(current);
        if info.super_class_id == 0 {
            break;
        }
        current = info.super_class_id;
    }

    let mut reader = RecordReader::new(field_data, id_size);
    let mut results = Vec::new();

    for &cid in &chain {
        let Some(info) = index.class_dumps.get(&cid) else {
            continue;
        };
        for field in &info.instance_fields {
            let field_size = value_byte_size(field.field_type, id_size);
            if field_size == 0 {
                return results;
            }
            if field.field_type == PRIM_TYPE_OBJECT_REF {
                let Some(ref_id) = reader.read_id() else {
                    return results;
                };
                if ref_id != 0 {
                    // field_names is preloaded in phase 3; look up by
                    // name_string_id without re-parsing strings (PAR-13).
                    if let Some(name) = index.field_names.get(&field.name_string_id)
                        && target_names.contains(&name.as_str())
                    {
                        results.push(ObjRef {
                            field_name: name.clone(),
                            ref_id,
                        });
                    }
                }
            } else if !reader.skip(field_size) {
                return results;
            }
        }
    }
    results
}

#[cfg(test)]
mod par_tests {
    use super::*;
    use crate::indexer::precise::PreciseIndex;
    use crate::warning::ParseWarning;

    #[test]
    fn extract_obj_refs_reads_names_from_field_names_map() {
        for id_size in [IdSize::Four, IdSize::Eight] {
            // class 100 has one object-ref field "name" (name_string_id = 7).
            let mut index = PreciseIndex::new();
            index.class_dumps.insert(
                100,
                crate::types::ClassDumpInfo {
                    class_object_id: 100,
                    super_class_id: 0,
                    instance_size: id_size.as_usize() as u32,
                    static_fields: vec![],
                    instance_fields: vec![crate::types::FieldDef {
                        name_string_id: 7,
                        field_type: PRIM_TYPE_OBJECT_REF,
                    }],
                    partial: false,
                },
            );
            index.field_names.insert(7, "name".to_string());
            // field_data: one object ref = 0xABCD.
            let field_data_full = 0xABCDu64.to_be_bytes();
            let field_data = &field_data_full[8 - id_size.as_usize()..];
            let refs = extract_obj_refs(field_data, 100, &["name"], &index, id_size);
            assert_eq!(refs.len(), 1, "id_size {id_size:?}");
            assert_eq!(refs[0].field_name, "name", "id_size {id_size:?}");
            assert_eq!(refs[0].ref_id, 0xABCD, "id_size {id_size:?}");
        }
    }

    /// Builds raw `INSTANCE_DUMP` sub-record bytes for `obj_id` (class
    /// `class_id`, one object-ref field pointing at `ref_id`), mirroring
    /// the `make_instance` encoding in `heap_reader.rs` tests. Returns
    /// `(data, offset)`; since this is the only record in `data`, the
    /// offset is always `0`.
    fn build_raw_instance_block(
        obj_id: u64,
        class_id: u64,
        ref_id: u64,
        id_size: IdSize,
    ) -> (Vec<u8>, u64) {
        let sz = id_size.as_usize();
        let ref_bytes_full = ref_id.to_be_bytes();
        let field_data = &ref_bytes_full[8 - sz..];
        let mut buf = vec![0x21u8];
        buf.extend_from_slice(&obj_id.to_be_bytes()[8 - sz..]);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&class_id.to_be_bytes()[8 - sz..]);
        buf.extend_from_slice(&(field_data.len() as u32).to_be_bytes());
        buf.extend_from_slice(field_data);
        (buf, 0)
    }

    /// Seeds `index` with a `CLASS_DUMP` for `class_id` declaring a
    /// single object-ref field named `"name"` keyed by `name_string_id`.
    fn seed_class_with_name_field(index: &mut PreciseIndex, class_id: u64, name_string_id: u64) {
        index.class_dumps.insert(
            class_id,
            crate::types::ClassDumpInfo {
                class_object_id: class_id,
                super_class_id: 0,
                instance_size: 8,
                static_fields: vec![],
                instance_fields: vec![crate::types::FieldDef {
                    name_string_id,
                    field_type: PRIM_TYPE_OBJECT_REF,
                }],
                partial: false,
            },
        );
        index.field_names.insert(name_string_id, "name".to_string());
    }

    #[test]
    fn round1_ignores_preseeded_non_thread_cache_entries() {
        let id_size = IdSize::Eight;
        // Ghost instance 0x99 (class 100, one "name" ref -> 0x777) placed
        // at offset 0 of `data`; 0x777 exists nowhere.
        let (data, ghost_offset) = build_raw_instance_block(0x99, 100, 0x777, id_size);
        let mut index = PreciseIndex::new();
        // class 100 + field_names as in the PAR-13 test above.
        seed_class_with_name_field(&mut index, 100, 7);
        index.instance_offsets.insert(0x99, ghost_offset);
        // Rounds are skipped entirely when thread_object_ids is empty
        // (resolve_all guard) — seed one thread whose instance is absent
        // so round 0 runs and returns an empty found0.
        index.thread_object_ids.insert(1, 0x10);

        let spec = crate::ThreadFieldSpec::default();
        let ctx = ResolveCtx {
            data: &data,
            id_size,
            heap_record_ranges: &[],
            filters: &[],
            entry_points: &[],
            thread_field_spec: &spec,
        };
        let mut obs = hprof_api::NullProgressObserver;
        let mut notifier = ProgressNotifier::new(&mut obs);
        let out = resolve_all(&ctx, &mut index, vec![], vec![], &mut notifier);

        assert!(
            out.warnings.as_slice().iter().all(|w| !matches!(
                w,
                ParseWarning::ObjectIdsNotFound { lowest, .. } if *lowest == 0x777
            )),
            "round 1 must not harvest refs from pre-seeded non-thread entries: {:?}",
            out.warnings
        );
    }
}
