//! Object array, primitive array, and ArrayList
//! pagination extractors.

use hprof_parser::RawInstance;

use super::helpers::{decode_prim_value, id_to_field_value, prim_elem_size};
use crate::engine::{CollectionPage, EntryInfo};
use crate::hprof_accessor::HprofAccessor;
use crate::resolvers::{decode_fields, extract_int, extract_obj_ref_id};

/// Extracts a page from an `ObjectArrayDump` directly.
///
/// Uses O(1) positional reads via [`ObjectArrayMeta`]
/// instead of deserializing all elements.
pub(super) fn try_object_array(
    accessor: &dyn HprofAccessor,
    array_id: u64,
    offset: usize,
    limit: usize,
) -> Option<CollectionPage> {
    let meta = accessor.find_object_array_meta(array_id)?;
    paginate_object_array(&meta, meta.num_elements as u64, offset, limit, accessor)
}

/// Extracts a page from a `PrimArrayDump` directly.
///
/// Returns `None` when `array_id` is not a primitive array, or when its element
/// type is not one of the eight hprof primitives — an empty page would be
/// indistinguishable from a genuinely empty array.
pub(super) fn try_prim_array(
    accessor: &dyn HprofAccessor,
    array_id: u64,
    offset: usize,
    limit: usize,
) -> Option<CollectionPage> {
    let (elem_type, bytes) = accessor.find_prim_array(array_id)?;
    let elem_size = prim_elem_size(elem_type)?;
    let total = (bytes.len() / elem_size) as u64;
    let clamped_offset = (offset as u64).min(total) as usize;
    let remaining = (total - clamped_offset as u64) as usize;
    let actual_limit = limit.min(remaining);

    let mut entries = Vec::with_capacity(actual_limit);
    for i in 0..actual_limit {
        let idx = clamped_offset + i;
        let byte_start = idx * elem_size;
        let slice = &bytes[byte_start..byte_start + elem_size];
        let value = decode_prim_value(elem_type, slice);
        entries.push(EntryInfo {
            index: idx,
            key: None,
            value,
        });
    }

    Some(CollectionPage {
        entries,
        total_count: total,
        offset: clamped_offset,
        has_more: (clamped_offset + actual_limit) < total as usize,
    })
}

/// Reads the `elementData` Object[] and `size` int,
/// then paginates.
pub(super) fn extract_array_list(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    offset: usize,
    limit: usize,
) -> Option<CollectionPage> {
    let fields = decode_fields(raw, accessor);

    let total = extract_int(&fields, "size")
        .or_else(|| extract_int(&fields, "elementCount"))
        .map(|v| v.max(0) as u64)?;
    let arr_id = extract_obj_ref_id(&fields, "elementData").filter(|id| *id != 0)?;
    let meta = accessor.find_object_array_meta(arr_id)?;
    let effective_total = total.min(meta.num_elements as u64);
    paginate_object_array(&meta, effective_total, offset, limit, accessor)
}

/// Paginates an object array via O(1) positional reads.
///
/// `total` is the logical element count. In
/// `try_object_array` it equals `meta.num_elements`; in
/// `extract_array_list` it comes from the ArrayList `size`
/// field and may be less than `meta.num_elements`.
///
/// Uses batch pre-resolution to cache instance offsets
/// before resolving individual elements, avoiding
/// per-element segment scans.
fn paginate_object_array(
    meta: &hprof_parser::ObjectArrayMeta,
    total: u64,
    offset: usize,
    limit: usize,
    accessor: &dyn HprofAccessor,
) -> Option<CollectionPage> {
    let clamped = (offset as u64).min(total) as usize;
    let remaining = (total - clamped as u64) as usize;
    let actual = limit.min(remaining);

    // Step 1: Read all page IDs via O(1) positional
    // access. id=0 represents null; failed reads map to 0.
    let element_ids: Vec<u64> = (0..actual)
        .map(|i| {
            let idx = (clamped + i) as u32;
            accessor
                .read_object_array_element(meta, idx)
                .unwrap_or_else(|| {
                    dbg_log!(
                        "read_object_array_element \
                         returned None at idx {}",
                        idx
                    );
                    0
                })
        })
        .collect();

    // Step 2: Batch pre-resolve uncached non-null IDs.
    let uncached: Vec<u64> = element_ids
        .iter()
        .copied()
        .filter(|&id| id != 0 && !accessor.contains_offset(&id))
        .collect();

    if !uncached.is_empty() {
        let batch = accessor.batch_find_instances(&uncached);
        accessor.insert_offset_batch(&batch.offsets);
    }

    // Step 3: Resolve all elements (batch-found IDs now
    // hit O(1) offset path).
    let entries: Vec<EntryInfo> = element_ids
        .into_iter()
        .enumerate()
        .map(|(i, id)| EntryInfo {
            index: clamped + i,
            key: None,
            value: id_to_field_value(id, accessor),
        })
        .collect();

    Some(CollectionPage {
        entries,
        total_count: total,
        offset: clamped,
        has_more: (clamped + actual) < total as usize,
    })
}
