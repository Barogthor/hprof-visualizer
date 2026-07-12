//! Object resolution for hprof heap sub-records.
//!
//! Provides methods on [`HprofFile`] for locating and
//! reading specific heap objects (instances, arrays)
//! via BinaryFuse8 segment filters.

use std::collections::HashSet;

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::RawInstance;
use crate::format::IdSize;
use crate::heap_reader::{HeapSubRecord, HeapSubRecordIter};
use crate::reader::RecordReader;
use crate::tags::HeapSubTag;

use crate::hprof_file::HprofFile;

/// Metadata for an `OBJECT_ARRAY_DUMP` sub-record.
///
/// Contains the array header without deserializing
/// elements. Use [`HprofFile::read_object_array_element`]
/// for O(1) positional access.
#[derive(Debug, Clone)]
pub struct ObjectArrayMeta {
    /// Class ID of the array's element type.
    pub class_id: u64,
    /// Number of elements in the array.
    pub num_elements: u32,
    /// Byte offset (relative to records section) of the
    /// first element in the array.
    pub elements_offset: u64,
}

/// Result of a batch instance resolution.
///
/// Contains both the parsed instances and their byte
/// offsets for caching via
/// [`PreciseIndex::insert_offset_batch`].
///
/// # Iteration order
///
/// Both `instances` and `offsets` are [`FxHashMap`]s
/// with **unspecified iteration order**. If an object ID
/// matches multiple segment filters (BinaryFuse8 false
/// positives), the winning entry is arbitrary but always
/// valid — it points to a physically present record.
///
/// Callers that need deterministic ordering should
/// collect into a `Vec` and sort.
#[derive(Debug)]
pub struct BatchResult {
    /// Parsed `INSTANCE_DUMP` results keyed by object ID.
    ///
    /// Iteration order is **unspecified** (see struct docs).
    pub instances: FxHashMap<u64, RawInstance>,
    /// Byte offsets (relative to records section) keyed
    /// by object ID, suitable for passing to
    /// [`PreciseIndex::insert_offset_batch`].
    ///
    /// Iteration order is **unspecified** (see struct docs).
    pub offsets: FxHashMap<u64, u64>,
}

/// Returns `true` if the range `[offset, offset+len)`
/// exceeds `limit`, treating overflow as out-of-bounds.
///
/// Used for range-checked reads where both offset and
/// length are variable. Simple `offset >= limit` guards
/// elsewhere do not need this helper.
fn exceeds_bounds(offset: usize, len: usize, limit: usize) -> bool {
    match offset.checked_add(len) {
        Some(end) => end > limit,
        None => true,
    }
}

impl HprofFile {
    /// Finds a `PRIMITIVE_ARRAY_DUMP` (sub-tag `0x23`)
    /// for `array_id`.
    ///
    /// Uses the same BinaryFuse8 segment filters as
    /// [`find_instance`]. Returns `(element_type,
    /// raw_bytes)` where `element_type` is the hprof
    /// primitive type code (5=char, 8=byte, etc.) and
    /// `raw_bytes` is the flat array data.
    ///
    /// Returns `None` if the array is not found (absent
    /// or filter false-positive).
    pub fn find_prim_array(&self, array_id: u64) -> Option<(u8, Vec<u8>)> {
        let id_size = self.header.id_size;
        self.scan_candidate_segments(array_id, |slice, _payload_start| {
            scan_for_prim_array(slice, array_id, id_size)
        })
    }

    /// Finds an `OBJECT_ARRAY_DUMP` (sub-tag `0x22`)
    /// for `array_id`.
    ///
    /// Uses BinaryFuse8 segment filters like
    /// [`find_prim_array`]. Returns `(element_class_id,
    /// element_ids)`.
    ///
    /// Returns `None` if not found (absent or filter
    /// false-positive).
    pub fn find_object_array(&self, array_id: u64) -> Option<(u64, Vec<u64>)> {
        let meta = self.find_object_array_meta(array_id)?;
        let n = meta.num_elements as usize;
        let mut elems = Vec::with_capacity(n);
        for i in 0..meta.num_elements {
            elems.push(self.read_object_array_element(&meta, i)?);
        }
        Some((meta.class_id, elems))
    }

    /// Returns metadata for an `OBJECT_ARRAY_DUMP`
    /// without deserializing elements. O(1) element
    /// access via [`read_object_array_element`].
    ///
    /// Returns `None` if not found.
    pub fn find_object_array_meta(&self, array_id: u64) -> Option<ObjectArrayMeta> {
        let id_size = self.header.id_size;
        self.scan_candidate_segments(array_id, |slice, payload_start| {
            scan_for_object_array_meta(slice, array_id, id_size, payload_start)
        })
    }

    /// Reads a single element from an
    /// `OBJECT_ARRAY_DUMP` at `index` via O(1)
    /// arithmetic.
    ///
    /// Returns `None` if `index >= meta.num_elements`
    /// or the computed offset is out of bounds.
    pub fn read_object_array_element(&self, meta: &ObjectArrayMeta, index: u32) -> Option<u64> {
        if index >= meta.num_elements {
            return None;
        }
        let id_sz = self.header.id_size.as_usize();
        let byte_offset = (index as usize)
            .checked_mul(id_sz)?
            .checked_add(meta.elements_offset as usize)?;
        let records = self.records_bytes();
        if exceeds_bounds(byte_offset, id_sz, records.len()) {
            return None;
        }
        let mut reader = RecordReader::new(
            &records[byte_offset..byte_offset + id_sz],
            self.header.id_size,
        );
        reader.read_id()
    }

    /// Reads an `INSTANCE_DUMP` sub-record at a known
    /// byte offset.
    ///
    /// `offset` is relative to the records section and
    /// must point to the sub-tag byte (0x21). Returns
    /// `None` if the data at `offset` is not a valid
    /// INSTANCE_DUMP.
    pub fn read_instance_at_offset(&self, offset: u64) -> Option<RawInstance> {
        let records = self.records_bytes();
        let start = usize::try_from(offset).ok()?;
        if start >= records.len() {
            return None;
        }
        let mut reader = RecordReader::new(&records[start..], self.header.id_size);
        let tag = reader.read_u8()?;
        if HeapSubTag::from(tag) != HeapSubTag::InstanceDump {
            return None;
        }
        let body = reader.parse_instance_dump_body()?;
        Some(RawInstance {
            class_object_id: body.class_object_id,
            data: body.field_data.to_vec(),
        })
    }

    /// Reads a `PRIMITIVE_ARRAY_DUMP` sub-record at a
    /// known byte offset.
    ///
    /// `offset` is relative to the records section and
    /// must point to the sub-tag byte (0x23). Returns
    /// `(element_type, raw_bytes)`.
    pub fn read_prim_array_at_offset(&self, offset: u64) -> Option<(u8, Vec<u8>)> {
        use crate::java_types::prim_array_elem_size;

        let records = self.records_bytes();
        let start = usize::try_from(offset).ok()?;
        if start >= records.len() {
            return None;
        }
        let mut reader = RecordReader::new(&records[start..], self.header.id_size);
        let tag = reader.read_u8()?;
        if HeapSubTag::from(tag) != HeapSubTag::PrimArrayDump {
            return None;
        }
        let _arr_id = reader.read_id()?;
        let _stack_serial = reader.read_u32()?;
        let num_elements = reader.read_u32()? as usize;
        let elem_type = reader.read_u8()?;
        let elem_size = prim_array_elem_size(elem_type)?;
        let byte_count = num_elements.checked_mul(elem_size)?;
        let data = reader.read_bytes(byte_count)?;
        Some((elem_type, data.to_vec()))
    }

    /// Scans heap segments that might contain
    /// `target_id` (per BinaryFuse8 filters) and returns
    /// the first match from `scanner`.
    ///
    /// `scanner` receives `(payload_slice,
    /// payload_start_offset)` for each overlapping heap
    /// record range.
    fn scan_candidate_segments<T, F>(&self, target_id: u64, scanner: F) -> Option<T>
    where
        F: Fn(&[u8], u64) -> Option<T>,
    {
        let records = self.records_bytes();

        let candidate_segs: Vec<usize> = self
            .segment_filters
            .iter()
            .filter(|f| f.contains(target_id))
            .map(|f| f.segment_index)
            .collect();

        if candidate_segs.is_empty() {
            return None;
        }

        for r in &self.heap_record_ranges {
            let Some(payload_end) = r.payload_start.checked_add(r.payload_length) else {
                continue;
            };

            for &seg in &candidate_segs {
                let Some((scan_from, scan_to)) =
                    self.scan_window_for(seg, r.payload_start, payload_end)
                else {
                    continue;
                };
                let Ok(start) = usize::try_from(scan_from) else {
                    continue;
                };
                if start >= records.len() {
                    continue;
                }
                let end = (scan_to as usize).min(records.len());
                if start >= end {
                    continue;
                }
                if let Some(result) = scanner(&records[start..end], scan_from) {
                    return Some(result);
                }
            }
        }

        None
    }

    /// Finds and returns the raw instance dump for
    /// `object_id`.
    ///
    /// Uses BinaryFuse8 segment filters to narrow
    /// candidate segments, then performs a targeted scan
    /// of overlapping heap record payloads.
    ///
    /// Returns `None` if the object is not found (absent
    /// or filter false-positive).
    pub fn find_instance(&self, object_id: u64) -> Option<(RawInstance, u64)> {
        let id_size = self.header.id_size;
        self.scan_candidate_segments(object_id, |slice, payload_start| {
            let (raw, rel_offset) = scan_for_instance(slice, object_id, id_size)?;
            let abs_offset = payload_start + rel_offset;
            Some((raw, abs_offset))
        })
    }

    /// Resolves multiple object instances in a single
    /// pass per segment, returning parsed instances and
    /// their byte offsets as a [`BatchResult`].
    ///
    /// Groups IDs by candidate segment (via
    /// `segment_filters.contains()`), then performs ONE
    /// linear scan per distinct segment collecting all
    /// matching `INSTANCE_DUMP` records. Segments are
    /// scanned in parallel via rayon.
    ///
    /// # Side effects
    ///
    /// This method is **side-effect-free**: it does NOT
    /// read or write the offset cache. The caller should
    /// pre-partition IDs (cached vs uncached) and call
    /// [`PreciseIndex::insert_offset_batch`] after.
    ///
    /// # Ordering
    ///
    /// The returned [`BatchResult`] maps have
    /// **unspecified iteration order**. See [`BatchResult`]
    /// docs for details.
    ///
    /// For IDs matched by multiple candidate segments
    /// (BinaryFuse8 false positives), the chosen offset
    /// is arbitrary but always valid — first segment
    /// result found during parallel merge wins.
    pub fn batch_find_instances(&self, object_ids: &[u64]) -> BatchResult {
        use crate::indexer::segment::SEGMENT_SIZE;
        self.batch_find_instances_inner(object_ids, SEGMENT_SIZE)
    }

    /// Internal implementation with configurable
    /// `segment_size` for testability.
    pub(crate) fn batch_find_instances_inner(
        &self,
        object_ids: &[u64],
        segment_size: usize,
    ) -> BatchResult {
        use crate::indexer::segment::SEGMENT_SIZE;

        let mut result = BatchResult {
            instances: FxHashMap::default(),
            offsets: FxHashMap::default(),
        };

        if object_ids.is_empty() {
            return result;
        }

        let records = self.records_bytes();
        let id_size = self.header.id_size;

        #[cfg(feature = "dev-profiling")]
        let _span = tracing::debug_span!(
            "batch_find_instances_parallel",
            num_uncached_ids = object_ids.len(),
        )
        .entered();

        // Phase 1 — Group IDs by candidate segment.
        // An ID may match multiple segment filters
        // (BinaryFuse8 false positives). Group it into
        // ALL matching segments.
        let mut seg_targets: FxHashMap<usize, HashSet<u64>> = FxHashMap::default();

        for &id in object_ids {
            for filter in &self.segment_filters {
                if filter.contains(id) {
                    seg_targets
                        .entry(filter.segment_index)
                        .or_default()
                        .insert(id);
                }
            }
        }

        // Phase 2 — Scan each segment group in parallel.
        #[cfg(feature = "dev-profiling")]
        tracing::debug!(
            seg_count = seg_targets.len(),
            "batch_find_instances_parallel segments"
        );
        let per_seg: Vec<_> = seg_targets
            .par_iter()
            .map(|(&seg_idx, targets)| {
                let seg_start = seg_idx as u64 * segment_size as u64;
                let seg_end = seg_start + segment_size as u64;
                let mut local_instances: FxHashMap<u64, RawInstance> = FxHashMap::default();
                let mut local_offsets: FxHashMap<u64, u64> = FxHashMap::default();

                for r in &self.heap_record_ranges {
                    let Some(payload_end) = r.payload_start.checked_add(r.payload_length) else {
                        continue;
                    };
                    let overlaps = r.payload_start < seg_end && payload_end > seg_start;
                    if !overlaps {
                        continue;
                    }
                    let (scan_from, scan_to) = if segment_size == SEGMENT_SIZE {
                        match self.scan_window_for(seg_idx, r.payload_start, payload_end) {
                            Some(window) => window,
                            None => continue,
                        }
                    } else {
                        (r.payload_start, payload_end)
                    };
                    let Ok(start) = usize::try_from(scan_from) else {
                        continue;
                    };
                    if start >= records.len() {
                        continue;
                    }
                    let end = (scan_to as usize).min(records.len());
                    if start >= end {
                        continue;
                    }
                    let found = scan_segment_for_instances(&records[start..end], targets, id_size);
                    for (obj_id, raw, offset) in found {
                        let abs_offset = start as u64 + offset;
                        local_instances.entry(obj_id).or_insert(raw);
                        local_offsets.entry(obj_id).or_insert(abs_offset);
                    }
                }
                (local_instances, local_offsets)
            })
            .collect();

        // Phase 3 — Sequential merge: first-found wins.
        // FxHashMap iteration order is unspecified, so
        // for IDs with BinaryFuse8 false positives
        // (found in multiple segment scans), the winning
        // offset is arbitrary but always valid —
        // scan_segment_for_instances only returns records
        // it physically found in the slice.
        for (local_instances, local_offsets) in per_seg {
            for (id, raw) in local_instances {
                result.instances.entry(id).or_insert(raw);
            }
            for (id, off) in local_offsets {
                result.offsets.entry(id).or_insert(off);
            }
        }

        result
    }
}

/// Scans heap sub-records for the first match.
///
/// Calls `extract` for each record with the record
/// reference, `tag_position` (byte offset of the
/// record's tag), and `cur_pos` (read cursor after
/// the record). Returns the first `Some` result.
fn scan_heap_for<T>(
    data: &[u8],
    id_size: IdSize,
    mut extract: impl FnMut(&HeapSubRecord<'_>, u64, u64) -> Option<T>,
) -> Option<T> {
    let mut iter = HeapSubRecordIter::new(data, id_size);
    loop {
        let record = iter.next()?;
        let tag_pos = iter.tag_position();
        let cur_pos = iter.position();
        if let Some(result) = extract(&record, tag_pos, cur_pos) {
            return Some(result);
        }
    }
}

fn scan_for_instance(data: &[u8], target_id: u64, id_size: IdSize) -> Option<(RawInstance, u64)> {
    scan_heap_for(data, id_size, |record, tag_pos, _| {
        if let HeapSubRecord::Instance {
            id,
            class_id,
            field_data,
        } = record
            && *id == target_id
        {
            Some((
                RawInstance {
                    class_object_id: *class_id,
                    data: field_data.to_vec(),
                },
                tag_pos,
            ))
        } else {
            None
        }
    })
}

fn scan_segment_for_instances(
    data: &[u8],
    target_ids: &HashSet<u64>,
    id_size: IdSize,
) -> Vec<(u64, RawInstance, u64)> {
    let mut results = Vec::new();
    let mut iter = HeapSubRecordIter::new(data, id_size);
    loop {
        let Some(record) = iter.next() else {
            return results;
        };
        if let HeapSubRecord::Instance {
            id,
            class_id,
            field_data,
        } = record
            && target_ids.contains(&id)
        {
            results.push((
                id,
                RawInstance {
                    class_object_id: class_id,
                    data: field_data.to_vec(),
                },
                iter.tag_position(),
            ));
        }
    }
}

fn scan_for_prim_array(data: &[u8], target_id: u64, id_size: IdSize) -> Option<(u8, Vec<u8>)> {
    scan_heap_for(data, id_size, |record, _, _| {
        if let HeapSubRecord::PrimArray {
            id,
            element_type,
            data: arr_data,
            ..
        } = record
            && *id == target_id
        {
            Some((*element_type, arr_data.to_vec()))
        } else {
            None
        }
    })
}

fn scan_for_object_array_meta(
    data: &[u8],
    target_id: u64,
    id_size: IdSize,
    data_base_offset: u64,
) -> Option<ObjectArrayMeta> {
    scan_heap_for(data, id_size, |record, _, cur_pos| {
        if let HeapSubRecord::ObjectArray {
            id,
            class_id,
            num_elements,
            elements_data,
        } = record
            && *id == target_id
        {
            let elements_offset = data_base_offset + cur_pos - elements_data.len() as u64;
            Some(ObjectArrayMeta {
                class_id: *class_id,
                num_elements: *num_elements,
                elements_offset,
            })
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn bounds_check_overflow_does_not_wrap() {
        let pos: usize = usize::MAX - 5;
        let num_bytes: usize = 10;
        let data_len: usize = 100;
        let overflows = pos.checked_add(num_bytes).is_none();
        assert!(overflows, "pos + num_bytes must be detected as overflow");
        assert!(
            pos.wrapping_add(num_bytes) < data_len,
            "wrapping_add would pass a naive bounds check"
        );
    }
}

#[cfg(all(test, feature = "test-utils"))]
mod builder_tests {
    use crate::hprof_file::HprofFile;
    use crate::indexer::HeapRecordRange;
    use crate::indexer::first_pass::offset_lookup::SegmentEntryPoint;
    use crate::test_utils::HprofTestBuilder;
    use std::cell::Cell;
    use std::io::Write;

    #[test]
    fn scan_candidate_segments_starts_at_entry_point() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0x99, 0, 100, &[0xAA])
            .build();
        let mut hfile = hfile_from_bytes(&bytes);
        let payload_start = hfile.heap_record_ranges[0].payload_start;
        let forged = payload_start + 3;
        hfile.entry_points = vec![SegmentEntryPoint {
            segment_index: 0,
            scan_offset: forged as usize,
        }];

        let observed: Cell<Option<u64>> = Cell::new(None);
        let _: Option<()> = hfile.scan_candidate_segments(0x99, |_slice, scan_from| {
            observed.set(Some(scan_from));
            None
        });
        assert_eq!(
            observed.get(),
            Some(forged),
            "scanner must start at the entry point, not payload_start"
        );
    }

    #[test]
    fn batch_find_inner_small_segment_size_matches_default() {
        let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8);
        for i in 1u64..=6 {
            builder = builder.add_instance(i, 0, i * 10, &[i as u8]);
        }
        let bytes = builder.build();
        let hfile = hfile_from_bytes(&bytes);
        let ids: Vec<u64> = (1..=6).collect();
        let small = hfile.batch_find_instances_inner(&ids, 1024);
        let default = hfile.batch_find_instances(&ids);
        assert_eq!(small.instances.len(), default.instances.len());
        for i in ids {
            assert_eq!(
                small.instances[&i].class_object_id, default.instances[&i].class_object_id,
                "the 1024 fallback must match the SEGMENT_SIZE window for ID {i}"
            );
        }
    }

    #[test]
    fn batch_find_instances_honours_entry_point_window() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0x99, 0, 100, &[0xAA])
            .build();
        let mut hfile = hfile_from_bytes(&bytes);
        let payload_end =
            hfile.heap_record_ranges[0].payload_start + hfile.heap_record_ranges[0].payload_length;
        // Entry point at payload_end empties the window, so the batch
        // scan must skip the object. Reverting Step 14 finds it.
        hfile.entry_points = vec![SegmentEntryPoint {
            segment_index: 0,
            scan_offset: payload_end as usize,
        }];
        let result = hfile.batch_find_instances(&[0x99]);
        assert!(
            result.instances.is_empty(),
            "an entry point at payload_end must empty the batch window"
        );
    }

    #[test]
    fn find_instance_returns_some_for_known_object_id() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xDEAD, 0, 100, &[1, 2, 3, 4])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        let (raw, _offset) = hfile.find_instance(0xDEAD).expect("must find instance");
        assert_eq!(raw.class_object_id, 100);
        assert_eq!(raw.data, vec![1u8, 2, 3, 4]);
    }

    #[test]
    fn find_instance_returns_none_for_unknown_object_id() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xDEAD, 0, 100, &[])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        assert!(hfile.find_instance(0xBEEF).is_none());
    }

    #[test]
    fn find_instance_two_instances_returns_correct_one() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0x0001, 0, 10, &[0xAA])
            .add_instance(0x0002, 0, 20, &[0xBB])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        let (r1, _) = hfile.find_instance(0x0001).unwrap();
        assert_eq!(r1.class_object_id, 10);
        assert_eq!(r1.data, vec![0xAAu8]);
        let (r2, _) = hfile.find_instance(0x0002).unwrap();
        assert_eq!(r2.class_object_id, 20);
        assert_eq!(r2.data, vec![0xBBu8]);
    }

    #[test]
    fn find_instance_non_empty_field_data_returns_correct_bytes() {
        let data = vec![0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xCAFE, 0, 42, &data)
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        let (raw, _) = hfile.find_instance(0xCAFE).unwrap();
        assert_eq!(raw.data, data);
    }

    #[test]
    fn find_prim_array_char_array_returns_elem_type_and_bytes() {
        let char_bytes = vec![0x00u8, 0x68, 0x00, 0x69];
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_prim_array(0xCAFE, 0, 2, 5, &char_bytes)
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        let result = hfile.find_prim_array(0xCAFE).expect("must find char array");
        assert_eq!(result.0, 5);
        assert_eq!(result.1, char_bytes);
    }

    #[test]
    fn find_prim_array_byte_array_returns_elem_type_and_bytes() {
        let byte_data = vec![0x68u8, 0x69];
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_prim_array(0xBEEF, 0, 2, 8, &byte_data)
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        let result = hfile.find_prim_array(0xBEEF).expect("must find byte array");
        assert_eq!(result.0, 8);
        assert_eq!(result.1, byte_data);
    }

    #[test]
    fn find_prim_array_unknown_id_returns_none() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_prim_array(0xCAFE, 0, 1, 8, &[0x41])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        assert!(hfile.find_prim_array(0xDEAD).is_none());
    }

    #[test]
    fn read_instance_at_offset_returns_correct_data() {
        let obj_id = 0xDEAD_u64;
        let class_id = 100_u64;
        let data = vec![1u8, 2, 3, 4];
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_root_thread_obj(obj_id, 1, 0)
            .add_instance(obj_id, 0, class_id, &data)
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        let offset = hfile
            .index
            .instance_offsets
            .get(obj_id)
            .expect("offset must be recorded");
        let raw = hfile
            .read_instance_at_offset(offset)
            .expect("must read instance");
        assert_eq!(raw.class_object_id, class_id);
        assert_eq!(raw.data, data);
    }

    // ── Task 1.5: batch 5 instances across 2+ segments ──

    #[test]
    fn batch_find_five_instances_returns_all_with_correct_data() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0x01, 0, 100, &[0xA1])
            .add_instance(0x02, 0, 200, &[0xA2])
            .add_instance(0x03, 0, 300, &[0xA3])
            .add_instance(0x04, 0, 400, &[0xA4])
            .add_instance(0x05, 0, 500, &[0xA5])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();

        let result = hfile.batch_find_instances(&[0x01, 0x02, 0x03, 0x04, 0x05]);

        assert_eq!(result.instances.len(), 5);
        assert_eq!(result.offsets.len(), 5);
        assert_eq!(result.instances[&0x01].class_object_id, 100);
        assert_eq!(result.instances[&0x01].data, vec![0xA1]);
        assert_eq!(result.instances[&0x03].class_object_id, 300);
        assert_eq!(result.instances[&0x05].class_object_id, 500);
        assert_eq!(result.instances[&0x05].data, vec![0xA5]);
    }

    // ── Task 1.5b: truncated sub-record tolerance ──

    #[test]
    fn batch_find_tolerates_truncated_sub_record() {
        let id_size = 8u32;

        let mut payload = Vec::new();

        // Valid INSTANCE_DUMP for 0xAA (26 bytes)
        payload.push(0x21);
        payload.extend_from_slice(&0xAAu64.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&100u64.to_be_bytes());
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.push(0xFF);

        // Valid INSTANCE_DUMP for 0xCC (26 bytes)
        payload.push(0x21);
        payload.extend_from_slice(&0xCCu64.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&150u64.to_be_bytes());
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.push(0xDD);

        // Truncated INSTANCE_DUMP: tag + only 2 bytes
        // of the 8-byte object ID — scanner stops here.
        payload.push(0x21);
        payload.extend_from_slice(&[0x00, 0x00]);

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_raw_heap_segment(&payload)
            .add_instance(0xBB, 0, 200, &[0xCC])
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();

        let result = hfile.batch_find_instances(&[0xAA, 0xCC, 0xBB]);

        assert!(
            result.instances.contains_key(&0xAA),
            "valid instance before truncation must be found"
        );
        assert!(
            result.instances.contains_key(&0xCC),
            "second valid instance before truncation must be found"
        );
        assert!(
            result.instances.contains_key(&0xBB),
            "instance in separate segment must be found"
        );
        assert_eq!(result.instances[&0xAA].class_object_id, 100);
        assert_eq!(result.instances[&0xCC].class_object_id, 150);
        assert_eq!(result.instances[&0xBB].class_object_id, 200);
    }

    // ── Task 1.5c: false-positive dedup ──

    #[test]
    fn batch_find_deduplicates_across_ranges() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xAA, 0, 100, &[0x11])
            .add_instance(0xBB, 0, 200, &[0x22])
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();

        let result = hfile.batch_find_instances(&[0xAA]);

        assert_eq!(result.instances.len(), 1, "ID must appear exactly once");
        assert_eq!(result.instances[&0xAA].class_object_id, 100);
        assert_eq!(result.instances[&0xAA].data, vec![0x11]);
    }

    // ── PAR-14: forged HeapRecordRange must not panic ──

    #[test]
    fn forged_overflowing_heap_range_does_not_panic() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0x1, 0, 10, &[0u8])
            .build();
        let mut hfile = hfile_from_bytes(&bytes);
        // A range no honest scan would emit: payload_start near u64::MAX.
        hfile.heap_record_ranges.push(HeapRecordRange {
            payload_start: u64::MAX - 1,
            payload_length: 4,
        });
        // Must skip the bad range gracefully, not panic on a slice.
        let _ = hfile.batch_find_instances(&[0x1]);
        let _ = hfile.find_instance(0x1);
    }

    // ── Task 1.6: non-existing IDs → empty map ──

    #[test]
    fn batch_find_nonexistent_ids_returns_empty() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xDEAD, 0, 100, &[])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();

        let result = hfile.batch_find_instances(&[0xBEEF, 0xCAFE]);

        assert!(result.instances.is_empty());
        assert!(result.offsets.is_empty());
    }

    // ── Task 1.7: mix of existing and non-existing ──

    #[test]
    fn batch_find_mix_existing_and_nonexistent() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0x01, 0, 100, &[0xAA])
            .add_instance(0x02, 0, 200, &[0xBB])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();

        let result = hfile.batch_find_instances(&[0x01, 0xDEAD, 0x02]);

        assert_eq!(result.instances.len(), 2);
        assert!(result.instances.contains_key(&0x01));
        assert!(result.instances.contains_key(&0x02));
        assert!(!result.instances.contains_key(&0xDEAD));
    }

    // ── Task 1.8: single ID matches find_instance ──

    #[test]
    fn batch_find_single_id_matches_find_instance() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xCAFE, 0, 42, &[1, 2, 3, 4])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();

        let (single, single_off) = hfile.find_instance(0xCAFE).unwrap();
        let batch = hfile.batch_find_instances(&[0xCAFE]);
        let batch_inst = &batch.instances[&0xCAFE];

        assert_eq!(single.class_object_id, batch_inst.class_object_id,);
        assert_eq!(single.data, batch_inst.data);
        assert_eq!(
            single_off, batch.offsets[&0xCAFE],
            "find_instance and batch offsets must match"
        );
    }

    // ── Story 11.3 Task 2: Parallel completeness tests ──

    #[test]
    fn parallel_batch_correctness_small_segment_size() {
        let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8);
        for i in 1u64..=10 {
            builder = builder.add_instance(i, 0, i * 100, &[i as u8]);
        }
        let bytes = builder.build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();

        let ids: Vec<u64> = (1..=10).collect();
        let result = hfile.batch_find_instances_inner(&ids, 1024);

        assert_eq!(result.instances.len(), 10, "all 10 instances must be found");
        for i in 1u64..=10 {
            let raw = &result.instances[&i];
            assert_eq!(
                raw.class_object_id,
                i * 100,
                "class_object_id mismatch for ID {i}"
            );
            assert_eq!(raw.data, vec![i as u8], "data mismatch for ID {i}");
        }
        assert_eq!(result.offsets.len(), 10);
    }

    #[test]
    fn parallel_batch_single_filter_returns_all_items() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0x10, 0, 100, &[0xAA])
            .add_instance(0x20, 0, 200, &[0xBB])
            .add_instance(0x30, 0, 300, &[0xCC])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();

        let result = hfile.batch_find_instances(&[0x10, 0x20, 0x30]);

        assert_eq!(result.instances.len(), 3);
        assert_eq!(result.instances[&0x10].class_object_id, 100);
        assert_eq!(result.instances[&0x20].class_object_id, 200);
        assert_eq!(result.instances[&0x30].class_object_id, 300);
    }

    #[test]
    fn parallel_batch_empty_slice_returns_empty() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0x01, 0, 100, &[0xAA])
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();

        let result = hfile.batch_find_instances(&[]);

        assert!(result.instances.is_empty());
        assert!(result.offsets.is_empty());
    }

    #[test]
    fn read_prim_array_at_offset_rejects_object_ref_elem_type() {
        let id_size = 8u32;
        let mut payload = Vec::new();
        payload.push(0x23); // PRIM_ARRAY_DUMP
        payload.extend_from_slice(&0xCAFEu64.to_be_bytes()); // array id
        payload.extend_from_slice(&0u32.to_be_bytes()); // stack serial
        payload.extend_from_slice(&2u32.to_be_bytes()); // num_elements
        payload.push(2); // PRIM_TYPE_OBJECT_REF — not a primitive
        payload.extend_from_slice(&[0u8; 16]); // 2 * id_size bytes

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_raw_heap_segment(&payload)
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let payload_start = hfile.heap_record_ranges[0].payload_start;
        assert!(
            hfile.read_prim_array_at_offset(payload_start).is_none(),
            "elem_type=2 (object ref) is not a valid primitive array element type"
        );
    }

    #[test]
    fn read_prim_array_at_offset_returns_correct_data() {
        let arr_id = 0xCAFE_u64;
        let elem_data = vec![0x00u8, 0x68, 0x00, 0x69];
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_prim_array(arr_id, 0, 2, 5, &elem_data)
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let hfile = HprofFile::from_path(tmp.path()).unwrap();
        let payload_start = hfile.heap_record_ranges[0].payload_start;
        let (elem_type, result_data) = hfile
            .read_prim_array_at_offset(payload_start)
            .expect("must read prim array");
        assert_eq!(elem_type, 5);
        assert_eq!(result_data, elem_data);
    }

    // ── Story 11.4: ObjectArrayMeta + O(1) reads ──

    fn hfile_from_bytes(bytes: &[u8]) -> HprofFile {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(bytes).unwrap();
        tmp.flush().unwrap();
        HprofFile::from_path(tmp.path()).unwrap()
    }

    #[test]
    fn scan_candidate_segments_bounded_window_still_finds_instance() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0x99, 0, 100, &[0xAA])
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let payload_start = hfile.heap_record_ranges[0].payload_start;
        let payload_end = payload_start + hfile.heap_record_ranges[0].payload_length;

        assert!(
            !hfile.entry_points.is_empty(),
            "first pass must have persisted at least one entry point"
        );
        assert_eq!(
            hfile.scan_window_for(0, payload_start, payload_end),
            Some((payload_start, payload_end)),
            "segment 0's window covers the whole single-record payload"
        );
        assert!(
            hfile.find_instance(0x99).is_some(),
            "the bounded scan must still find the instance"
        );
    }

    #[test]
    fn find_object_array_meta_id_size_8() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 0xCC, &[0x1, 0x2, 0x3])
            .build();
        let hfile = hfile_from_bytes(&bytes);

        let meta = hfile.find_object_array_meta(0xA).expect("must find meta");
        assert_eq!(meta.class_id, 0xCC);
        assert_eq!(meta.num_elements, 3);

        assert_eq!(hfile.read_object_array_element(&meta, 0), Some(0x1));
        assert_eq!(hfile.read_object_array_element(&meta, 1), Some(0x2));
        assert_eq!(hfile.read_object_array_element(&meta, 2), Some(0x3));
        assert_eq!(
            hfile.read_object_array_element(&meta, 3),
            None,
            "out of bounds"
        );

        assert!(hfile.find_object_array_meta(0xBEEF).is_none(), "unknown ID");
    }

    #[test]
    fn find_object_array_meta_reports_elements_offset() {
        let id_size = 8u32;
        let elements = [0x1u64, 0x2u64, 0x3u64];
        let mut payload = Vec::new();
        payload.push(0x22u8); // OBJECT_ARRAY_DUMP
        payload.extend_from_slice(&0xAu64.to_be_bytes()); // array id
        payload.extend_from_slice(&0u32.to_be_bytes()); // stack serial
        payload.extend_from_slice(&(elements.len() as u32).to_be_bytes());
        payload.extend_from_slice(&0xCCu64.to_be_bytes()); // class id
        for elem in elements {
            payload.extend_from_slice(&elem.to_be_bytes());
        }

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_raw_heap_segment(&payload)
            .build();
        let hfile = hfile_from_bytes(&bytes);

        let meta = hfile.find_object_array_meta(0xA).expect("must find meta");
        let payload_start = hfile.heap_record_ranges[0].payload_start;
        let expected_elements_offset = payload_start + 1 + 8 + 4 + 4 + 8;
        assert_eq!(meta.elements_offset, expected_elements_offset);

        assert_eq!(hfile.read_object_array_element(&meta, 0), Some(0x1));
        assert_eq!(hfile.read_object_array_element(&meta, 2), Some(0x3));
    }

    #[test]
    fn find_object_array_meta_id_size_4() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 4)
            .add_object_array(0xA, 0, 0xCC, &[0x1, 0x2, 0x3])
            .build();
        let hfile = hfile_from_bytes(&bytes);

        let meta = hfile.find_object_array_meta(0xA).expect("must find meta");
        assert_eq!(meta.class_id, 0xCC);
        assert_eq!(meta.num_elements, 3);

        assert_eq!(hfile.read_object_array_element(&meta, 0), Some(0x1));
        assert_eq!(hfile.read_object_array_element(&meta, 2), Some(0x3));
        assert_eq!(hfile.read_object_array_element(&meta, 3), None);
    }

    #[test]
    fn find_object_array_meta_empty_array() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 0xCC, &[])
            .build();
        let hfile = hfile_from_bytes(&bytes);

        let meta = hfile.find_object_array_meta(0xA).expect("must find meta");
        assert_eq!(meta.num_elements, 0);
        assert_eq!(hfile.read_object_array_element(&meta, 0), None);
    }

    #[test]
    fn find_object_array_meta_skips_preceding_sub_records() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xFF, 0, 100, &[0xDE, 0xAD])
            .add_object_array(0xA, 0, 0xCC, &[0x42])
            .build();
        let hfile = hfile_from_bytes(&bytes);

        let meta = hfile.find_object_array_meta(0xA).expect("must find meta");
        assert_eq!(meta.num_elements, 1);
        assert_eq!(hfile.read_object_array_element(&meta, 0), Some(0x42));
    }

    #[test]
    fn find_object_array_meta_truncated_returns_none() {
        let id_size = 8u32;
        let mut payload = Vec::new();
        payload.push(0x22u8);
        payload.extend_from_slice(&0xAu64.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&3u32.to_be_bytes());
        payload.extend_from_slice(&0xCCu64.to_be_bytes());
        payload.extend_from_slice(&0x1u64.to_be_bytes());

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_raw_heap_segment(&payload)
            .build();
        let hfile = hfile_from_bytes(&bytes);

        assert!(
            hfile.find_object_array_meta(0xA).is_none(),
            "truncated array must return None"
        );
    }

    // ── Story 11.6 Task 1.4: find_instance returns offset ──

    #[test]
    fn find_instance_returns_valid_offset() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xDEAD, 0, 100, &[1, 2, 3, 4])
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let (raw, offset) = hfile.find_instance(0xDEAD).unwrap();
        assert_eq!(raw.class_object_id, 100);

        let re_read = hfile
            .read_instance_at_offset(offset)
            .expect("offset must point to valid record");
        assert_eq!(re_read.class_object_id, 100);
        assert_eq!(re_read.data, vec![1u8, 2, 3, 4]);
    }

    #[test]
    fn find_object_array_composition_matches_original() {
        let elements = vec![0x10u64, 0x20, 0x30];
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);

        let (class_id, elems) = hfile.find_object_array(0xA).expect("composition must work");
        assert_eq!(class_id, 100);
        assert_eq!(elems, elements);
    }
}
