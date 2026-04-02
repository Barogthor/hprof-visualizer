//! Collection pagination: type dispatch and extractors.
//!
//! Resolves a page of entries from a Java collection
//! object by identifying its concrete type and delegating
//! to the appropriate extractor.

mod background_walker;
mod chain_walker;
mod skip_index;

use hprof_parser::{
    PRIM_TYPE_BOOLEAN, PRIM_TYPE_BYTE, PRIM_TYPE_CHAR,
    PRIM_TYPE_DOUBLE, PRIM_TYPE_FLOAT, PRIM_TYPE_INT,
    PRIM_TYPE_LONG, PRIM_TYPE_SHORT, RawInstance,
};

use crate::engine::{CollectionPage, EntryInfo, FieldValue};
use crate::field_utils::{
    extract_int, extract_obj_ref_id, find_collection_size,
};
use crate::hprof_accessor::HprofAccessor;
use crate::resolver::decode_fields;

pub(crate) use background_walker::{
    MAX_WALKERS, WalkMessage, WalkerHandle, walk_collection_background,
};
use chain_walker::{seek_to_checkpoint_node, walk_hashmap_chain, walk_linked_list_chain};
use skip_index::SkipCheckpoint;
pub(crate) use skip_index::{SKIP_INTERVAL, SkipIndex};

/// Minimum number of uncached head IDs required to use
/// `batch_find_instances`. Below this threshold the fixed
/// overhead of rayon+segment grouping exceeds the gain.
const BATCH_THRESHOLD: usize = 16;

/// Distinguishes standard HashMap from ConcurrentHashMap,
/// which uses different field names for node values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MapKind {
    Standard,
    Concurrent,
}

impl MapKind {
    /// Returns the field name used for node values.
    fn val_field_name(self) -> &'static str {
        match self {
            MapKind::Standard => "value",
            MapKind::Concurrent => "val",
        }
    }
}

/// Groups common pagination parameters to reduce
/// function argument count.
pub(crate) struct PaginationContext<'a> {
    pub(crate) offset: usize,
    pub(crate) limit: usize,
    pub(crate) skip_index: Option<&'a mut SkipIndex>,
}

impl<'a> PaginationContext<'a> {
    pub(crate) fn new(
        offset: usize,
        limit: usize,
        skip_index: Option<&'a mut SkipIndex>,
    ) -> Self {
        Self {
            offset,
            limit,
            skip_index,
        }
    }
}

/// Extractor function signature for collection types.
type ExtractorFn = fn(
    &dyn HprofAccessor,
    &RawInstance,
    PaginationContext<'_>,
) -> Option<CollectionPage>;

fn extract_array_list_with_si(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    extract_array_list(
        accessor, raw, ctx.offset, ctx.limit,
    )
}

fn extract_standard_map(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    extract_hash_map(accessor, raw, MapKind::Standard, ctx)
}

fn extract_concurrent_map(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    extract_hash_map(
        accessor, raw, MapKind::Concurrent, ctx,
    )
}

/// Maps collection short names to their extractor.
///
/// Must stay in sync with `COLLECTION_CLASS_SUFFIXES`
/// in `engine_impl/mod.rs` (that list is a superset —
/// it includes types detected for entry count but not
/// yet paginated).
const COLLECTION_EXTRACTORS: &[(&str, ExtractorFn)] = &[
    ("ArrayList", extract_array_list_with_si),
    ("CopyOnWriteArrayList", extract_array_list_with_si),
    ("Vector", extract_array_list_with_si),
    ("HashMap", extract_standard_map),
    ("LinkedHashMap", extract_standard_map),
    ("ConcurrentHashMap", extract_concurrent_map),
    ("HashSet", extract_hash_set),
    ("LinkedHashSet", extract_hash_set),
    ("LinkedList", extract_linked_list),
];

/// Returns a page from the collection identified by
/// `collection_id`, or `None` if unsupported/not found.
pub(crate) fn get_page(
    accessor: &dyn HprofAccessor,
    collection_id: u64,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    let offset = ctx.offset;
    let limit = ctx.limit;

    // Try as Object[] or primitive[] first
    if let Some(page) =
        try_object_array(accessor, collection_id, offset, limit)
    {
        dbg_log!(
            "get_page(0x{:X}, {}, {}): \
             Object[] -> {} entries",
            collection_id,
            offset,
            limit,
            page.entries.len()
        );
        return Some(page);
    }
    if let Some(page) =
        try_prim_array(accessor, collection_id, offset, limit)
    {
        dbg_log!(
            "get_page(0x{:X}, {}, {}): \
             prim[] -> {} entries",
            collection_id,
            offset,
            limit,
            page.entries.len()
        );
        return Some(page);
    }

    // Resolve as instance and dispatch by class name
    let raw = match accessor.read_instance(collection_id) {
        Some(r) => r,
        None => {
            dbg_log!(
                "get_page(0x{:X}): instance not found",
                collection_id
            );
            return None;
        }
    };
    let class_name =
        match accessor.class_name(raw.class_object_id) {
            Some(cn) => cn,
            None => {
                dbg_log!(
                    "get_page(0x{:X}): class_name \
                     missing for class_obj=0x{:X}",
                    collection_id,
                    raw.class_object_id
                );
                return None;
            }
        };
    let short = class_name
        .rsplit('.')
        .next()
        .unwrap_or(class_name);

    match_extractor(short, accessor, &raw, ctx)
}

fn match_extractor(
    short_name: &str,
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    for &(name, extractor) in COLLECTION_EXTRACTORS {
        if short_name.eq_ignore_ascii_case(name) {
            return extractor(accessor, raw, ctx);
        }
    }
    None
}

/// Extracts a page from an `ObjectArrayDump` directly.
///
/// Uses O(1) positional reads via [`ObjectArrayMeta`]
/// instead of deserializing all elements.
fn try_object_array(
    accessor: &dyn HprofAccessor,
    array_id: u64,
    offset: usize,
    limit: usize,
) -> Option<CollectionPage> {
    let meta = accessor.find_object_array_meta(array_id)?;
    paginate_object_array(
        &meta,
        meta.num_elements as u64,
        offset,
        limit,
        accessor,
    )
}

/// Extracts a page from a `PrimArrayDump` directly.
fn try_prim_array(
    accessor: &dyn HprofAccessor,
    array_id: u64,
    offset: usize,
    limit: usize,
) -> Option<CollectionPage> {
    let (elem_type, bytes) = accessor.find_prim_array(array_id)?;
    let Some(elem_size) = prim_elem_size(elem_type) else {
        return Some(CollectionPage {
            entries: vec![],
            total_count: 0,
            offset: 0,
            has_more: false,
        });
    };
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
fn extract_array_list(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    offset: usize,
    limit: usize,
) -> Option<CollectionPage> {
    let fields = decode_fields(raw, accessor);

    let total = extract_int(&fields, "size")
        .or_else(|| extract_int(&fields, "elementCount"))
        .map(|v| v.max(0) as u64)?;
    let arr_id = extract_obj_ref_id(&fields, "elementData")
        .filter(|id| *id != 0)?;
    let meta = accessor.find_object_array_meta(arr_id)?;
    let effective_total =
        total.min(meta.num_elements as u64);
    paginate_object_array(
        &meta,
        effective_total,
        offset,
        limit,
        accessor,
    )
}

/// Walks `table` Node[] for HashMap / ConcurrentHashMap.
///
/// When a `SkipIndex` is provided and `offset > 0`,
/// resumes from the nearest checkpoint instead of walking
/// from slot 0. Records new checkpoints during traversal.
fn extract_hash_map(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    map_kind: MapKind,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    let offset = ctx.offset;
    let limit = ctx.limit;
    let mut skip_index = ctx.skip_index;
    let fields = decode_fields(raw, accessor);

    let val_field_name = map_kind.val_field_name();
    let total = find_collection_size(&fields)?;
    let table_arr_id = extract_obj_ref_id(&fields, "table")
        .filter(|id| *id != 0)?;
    let (_class_id, table_elements) =
        accessor.find_object_array(table_arr_id)?;

    // Determine start position via skip-index checkpoint
    let mut checkpoint_index: usize = 0;
    let mut start_slot: usize = 0;
    let mut resume_node_id: Option<u64> = None;

    if let Some(si) = skip_index.as_deref()
        && offset > 0
        && let Some((ci, cp)) = si.nearest_before(offset)
    {
        match cp {
            SkipCheckpoint::HashMapSlot {
                slot_index,
                node_id,
            } => {
                if *slot_index < table_elements.len() {
                    checkpoint_index = ci;
                    start_slot = *slot_index;
                    resume_node_id = Some(*node_id);
                }
            }
            _ => {
                dbg_log!(
                    "mismatched checkpoint variant \
                     in extract_hash_map"
                );
                return None;
            }
        }
    }

    preresolve_head_ids(
        accessor,
        &table_elements[start_slot..],
    );

    let adjusted_offset = offset - checkpoint_index;
    let target_count = adjusted_offset + limit;
    let mut all_entries: Vec<(FieldValue, FieldValue)> =
        Vec::new();
    let mut visited = std::collections::HashSet::new();

    for (slot_rel, &slot_id) in
        table_elements[start_slot..].iter().enumerate()
    {
        let current_slot = start_slot + slot_rel;
        if slot_id == 0 {
            continue;
        }
        let mut node_id = slot_id;

        // Resume from checkpoint if needed
        if let Some(target) = resume_node_id.take() {
            node_id = seek_to_checkpoint_node(
                accessor,
                node_id,
                target,
                &mut visited,
            );
            if node_id == 0 {
                return extract_hash_map_full(
                    accessor,
                    &table_elements,
                    total,
                    offset,
                    limit,
                    val_field_name,
                    skip_index,
                );
            }
        }

        let chain = walk_hashmap_chain(
            accessor,
            node_id,
            current_slot,
            val_field_name,
            &mut visited,
            skip_index.as_deref_mut(),
            checkpoint_index,
            all_entries.len(),
            target_count,
        );
        all_entries.extend(chain);

        if all_entries.len() >= target_count {
            break;
        }
    }

    if all_entries.len() < target_count
        && let Some(si) = skip_index
    {
        si.mark_complete();
    }

    preresolve_kv_page(
        accessor, &all_entries, adjusted_offset, limit,
    );

    paginate_kv_entries(
        &all_entries,
        total,
        adjusted_offset,
        limit,
        checkpoint_index,
    )
}

/// Full walk fallback for HashMap when checkpoint resume
/// fails.
fn extract_hash_map_full(
    accessor: &dyn HprofAccessor,
    table_elements: &[u64],
    total: u64,
    offset: usize,
    limit: usize,
    val_field_name: &str,
    mut skip_index: Option<&mut SkipIndex>,
) -> Option<CollectionPage> {
    preresolve_head_ids(accessor, table_elements);

    let target_count = offset + limit;
    let mut all_entries: Vec<(FieldValue, FieldValue)> =
        Vec::new();
    let mut visited = std::collections::HashSet::new();

    for (current_slot, &slot_id) in
        table_elements.iter().enumerate()
    {
        if slot_id == 0 {
            continue;
        }
        let chain = walk_hashmap_chain(
            accessor,
            slot_id,
            current_slot,
            val_field_name,
            &mut visited,
            skip_index.as_deref_mut(),
            0,
            all_entries.len(),
            target_count,
        );
        all_entries.extend(chain);
        if all_entries.len() >= target_count {
            break;
        }
    }

    if all_entries.len() < target_count
        && let Some(si) = skip_index
    {
        si.mark_complete();
    }

    preresolve_kv_page(
        accessor, &all_entries, offset, limit,
    );
    paginate_kv_entries(
        &all_entries, total, offset, limit, 0,
    )
}

/// Batch pre-resolves uncached table head node IDs
/// when the number of uncached heads exceeds
/// [`BATCH_THRESHOLD`].
fn preresolve_head_ids(
    accessor: &dyn HprofAccessor,
    table_slice: &[u64],
) {
    let uncached: Vec<u64> = table_slice
        .iter()
        .copied()
        .filter(|&id| {
            id != 0 && !accessor.contains_offset(&id)
        })
        .collect();
    if uncached.len() >= BATCH_THRESHOLD {
        let batch =
            accessor.batch_find_instances(&uncached);
        accessor.insert_offset_batch(&batch.offsets);
    }
}

/// Batch pre-resolves uncached key/value object IDs
/// for the visible page window.
fn preresolve_kv_page(
    accessor: &dyn HprofAccessor,
    entries: &[(FieldValue, FieldValue)],
    adjusted_offset: usize,
    limit: usize,
) {
    let start = adjusted_offset;
    let end = (adjusted_offset + limit).min(entries.len());
    if start >= end {
        return;
    }
    let obj_ids: Vec<u64> = entries[start..end]
        .iter()
        .flat_map(|(k, v)| [k, v])
        .filter_map(|fv| match fv {
            FieldValue::ObjectRef { id, .. }
                if *id != 0 =>
            {
                Some(*id)
            }
            _ => None,
        })
        .filter(|id| !accessor.contains_offset(id))
        .collect();
    if !obj_ids.is_empty() {
        let batch =
            accessor.batch_find_instances(&obj_ids);
        accessor.insert_offset_batch(&batch.offsets);
    }
}

/// HashSet delegates to its backing HashMap `map` field.
fn extract_hash_set(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    let offset = ctx.offset;
    let limit = ctx.limit;
    let skip_index = ctx.skip_index;
    let fields = decode_fields(raw, accessor);

    let map_id = extract_obj_ref_id(&fields, "map")
        .filter(|id| *id != 0)?;

    let map_raw = accessor.read_instance(map_id)?;
    let page = extract_hash_map(
        accessor,
        &map_raw,
        MapKind::Standard,
        PaginationContext {
            offset,
            limit,
            skip_index,
        },
    )?;

    // Convert map entries to set entries (keys only)
    let entries = page
        .entries
        .into_iter()
        .map(|e| EntryInfo {
            index: e.index,
            key: None,
            value: e.key.unwrap_or(FieldValue::Null),
        })
        .collect();

    Some(CollectionPage {
        entries,
        total_count: page.total_count,
        offset: page.offset,
        has_more: page.has_more,
    })
}

/// Walks `first` → `next` chain for LinkedList.
///
/// When a `SkipIndex` is provided and `offset > 0`,
/// resumes from the nearest checkpoint instead of
/// walking from the head. Records new checkpoints
/// during traversal for future page requests.
fn extract_linked_list(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    let offset = ctx.offset;
    let limit = ctx.limit;
    let mut skip_index = ctx.skip_index;
    let fields = decode_fields(raw, accessor);

    let total = extract_int(&fields, "size").map(|v| v.max(0) as u64)?;
    let mut node_id = extract_obj_ref_id(&fields, "first").unwrap_or(0);

    // Determine start position via skip-index checkpoint
    let mut checkpoint_index: usize = 0;
    if let Some(si) = skip_index.as_deref()
        && offset > 0
        && let Some((ci, cp)) = si.nearest_before(offset)
    {
        match cp {
            SkipCheckpoint::LinkedListNode { node_id: cp_node } => {
                node_id = *cp_node;
                checkpoint_index = ci;
            }
            _ => {
                dbg_log!(
                    "mismatched checkpoint variant \
                     in extract_linked_list"
                );
                return None;
            }
        }
    }

    let adjusted_offset = offset - checkpoint_index;
    let target_count = adjusted_offset + limit;
    let max_iter = (total as usize).saturating_sub(checkpoint_index);
    let mut visited = std::collections::HashSet::new();

    let (items, final_node_id) = walk_linked_list_chain(
        accessor,
        node_id,
        &mut visited,
        skip_index.as_deref_mut(),
        checkpoint_index,
        target_count,
        max_iter,
    );

    // Mark complete if chain ended
    if final_node_id == 0
        && let Some(si) = skip_index
    {
        si.mark_complete();
    }

    // Batch pre-resolve uncached item object IDs
    let clamped_offset = (adjusted_offset as u64).min(total) as usize;
    let ll_end = (clamped_offset + limit).min(items.len());
    if clamped_offset < ll_end {
        let obj_ids: Vec<u64> = items[clamped_offset..ll_end]
            .iter()
            .filter_map(|fv| match fv {
                FieldValue::ObjectRef { id, .. } if *id != 0 => Some(*id),
                _ => None,
            })
            .filter(|id| !accessor.contains_offset(id))
            .collect();
        if !obj_ids.is_empty() {
            let batch =
                accessor.batch_find_instances(&obj_ids);
            accessor
                .insert_offset_batch(&batch.offsets);
        }
    }

    let page_items: Vec<EntryInfo> = items
        .into_iter()
        .skip(clamped_offset)
        .take(limit)
        .enumerate()
        .map(|(i, value)| EntryInfo {
            index: checkpoint_index + clamped_offset + i,
            key: None,
            value,
        })
        .collect();
    let actual_end = checkpoint_index + clamped_offset + page_items.len();

    Some(CollectionPage {
        entries: page_items,
        total_count: total,
        offset: checkpoint_index + clamped_offset,
        has_more: (actual_end as u64) < total,
    })
}

// --- Helpers ---

/// Paginates an object array via O(1) positional reads.
///
/// `total` is the logical element count. In
/// `try_object_array` it equals `meta.num_elements`; in
/// `extract_array_list` it comes from the ArrayList `size`
/// field and may be less than `meta.num_elements`.
///
/// Uses batch pre-resolution (Story 11.2) to cache
/// instance offsets before resolving individual elements,
/// avoiding per-element segment scans.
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
        .filter(|&id| {
            id != 0 && !accessor.contains_offset(&id)
        })
        .collect();

    if !uncached.is_empty() {
        let batch =
            accessor.batch_find_instances(&uncached);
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

/// Paginates key-value pairs collected from hash maps.
///
/// `base_index` is the logical index of the first element in `all`
/// (non-zero when resuming from a skip-index checkpoint).
fn paginate_kv_entries(
    all: &[(FieldValue, FieldValue)],
    total: u64,
    offset: usize,
    limit: usize,
    base_index: usize,
) -> Option<CollectionPage> {
    let clamped_offset = offset.min(all.len());
    let remaining = all.len() - clamped_offset;
    let actual_limit = limit.min(remaining);

    let entries: Vec<EntryInfo> = all[clamped_offset..clamped_offset + actual_limit]
        .iter()
        .enumerate()
        .map(|(i, (k, v))| EntryInfo {
            index: base_index + clamped_offset + i,
            key: Some(k.clone()),
            value: v.clone(),
        })
        .collect();
    let actual_end = base_index + clamped_offset + entries.len();

    Some(CollectionPage {
        entries,
        total_count: total,
        offset: base_index + clamped_offset,
        has_more: (actual_end as u64) < total,
    })
}

/// Converts an object ID to a `FieldValue`.
fn id_to_field_value(
    id: u64,
    accessor: &dyn HprofAccessor,
) -> FieldValue {
    if id == 0 {
        return FieldValue::Null;
    }
    let meta =
        crate::engine_impl::resolve_object_metadata(
            accessor, id,
        );
    FieldValue::ObjectRef {
        id,
        class_name: meta.class_name,
        entry_count: meta.entry_count,
        inline_value: meta.inline_value,
    }
}

/// Returns element byte size for a primitive array type.
fn prim_elem_size(elem_type: u8) -> Option<usize> {
    match elem_type {
        PRIM_TYPE_BOOLEAN => Some(1),
        PRIM_TYPE_CHAR => Some(2),
        PRIM_TYPE_FLOAT => Some(4),
        PRIM_TYPE_DOUBLE => Some(8),
        PRIM_TYPE_BYTE => Some(1),
        PRIM_TYPE_SHORT => Some(2),
        PRIM_TYPE_INT => Some(4),
        PRIM_TYPE_LONG => Some(8),
        _ => None,
    }
}

/// Decodes a single primitive value from raw bytes.
fn decode_prim_value(elem_type: u8, bytes: &[u8]) -> FieldValue {
    use byteorder::{BigEndian, ReadBytesExt};
    use std::io::Cursor;
    let mut c = Cursor::new(bytes);
    match elem_type {
        PRIM_TYPE_BOOLEAN => FieldValue::Bool(c.read_u8().unwrap_or(0) != 0),
        PRIM_TYPE_CHAR => {
            let code = c.read_u16::<BigEndian>().unwrap_or(0);
            let ch = char::from_u32(code as u32).unwrap_or(char::REPLACEMENT_CHARACTER);
            FieldValue::Char(ch)
        }
        PRIM_TYPE_FLOAT => FieldValue::Float(c.read_f32::<BigEndian>().unwrap_or(0.0)),
        PRIM_TYPE_DOUBLE => FieldValue::Double(c.read_f64::<BigEndian>().unwrap_or(0.0)),
        PRIM_TYPE_BYTE => FieldValue::Byte(c.read_i8().unwrap_or(0)),
        PRIM_TYPE_SHORT => FieldValue::Short(c.read_i16::<BigEndian>().unwrap_or(0)),
        PRIM_TYPE_INT => FieldValue::Int(c.read_i32::<BigEndian>().unwrap_or(0)),
        PRIM_TYPE_LONG => FieldValue::Long(c.read_i64::<BigEndian>().unwrap_or(0)),
        _ => FieldValue::Null,
    }
}

#[cfg(test)]
mod tests;
