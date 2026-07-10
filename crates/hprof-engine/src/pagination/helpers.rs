//! Shared pagination helpers: batch pre-resolution,
//! key-value pagination, primitive decoding.

use hprof_parser::{
    PRIM_TYPE_BOOLEAN, PRIM_TYPE_BYTE, PRIM_TYPE_CHAR, PRIM_TYPE_DOUBLE, PRIM_TYPE_FLOAT,
    PRIM_TYPE_INT, PRIM_TYPE_LONG, PRIM_TYPE_SHORT,
};

use crate::engine::{CollectionPage, EntryInfo, FieldValue};
use crate::hprof_accessor::HprofAccessor;
use crate::runtime_warning::{RuntimeWarning, RuntimeWarningLog};

/// Minimum number of uncached head IDs required to use
/// `batch_find_instances`. Below this threshold the fixed
/// overhead of rayon+segment grouping exceeds the gain.
pub(super) const BATCH_THRESHOLD: usize = 16;

/// Batch pre-resolves uncached table head node IDs
/// when the number of uncached heads exceeds
/// [`BATCH_THRESHOLD`].
pub(super) fn preresolve_head_ids(accessor: &dyn HprofAccessor, table_slice: &[u64]) {
    let uncached: Vec<u64> = table_slice
        .iter()
        .copied()
        .filter(|&id| id != 0 && !accessor.contains_offset(&id))
        .collect();
    if uncached.len() >= BATCH_THRESHOLD {
        let batch = accessor.batch_find_instances(&uncached);
        accessor.insert_offset_batch(&batch.offsets);
    }
}

/// Batch pre-resolves uncached key/value object IDs
/// for the visible page window.
pub(super) fn preresolve_kv_page(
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
            FieldValue::ObjectRef { id, .. } if *id != 0 => Some(*id),
            _ => None,
        })
        .filter(|id| !accessor.contains_offset(id))
        .collect();
    if !obj_ids.is_empty() {
        let batch = accessor.batch_find_instances(&obj_ids);
        accessor.insert_offset_batch(&batch.offsets);
    }
}

/// Paginates key-value pairs collected from hash maps.
///
/// `base_index` is the logical index of the first element in `all`
/// (non-zero when resuming from a skip-index checkpoint). `total` drives the
/// reported `total_count`, already capped by [`resolve_total_count`]. `declared`
/// is the raw `size` from the dump and drives the `has_more` comparison, guarded
/// by `exhausted`: when the walk saw the whole map, `has_more` is forced to
/// `false`, which is what makes that guard load-bearing rather than a tautology.
pub(super) fn paginate_kv_entries(
    all: &[(FieldValue, FieldValue)],
    total: u64,
    declared: u64,
    offset: usize,
    limit: usize,
    base_index: usize,
    exhausted: bool,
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
        has_more: !exhausted && (actual_end as u64) < declared,
    })
}

/// Pushes `warning` when a sink is attached.
pub(super) fn emit(warnings: Option<&RuntimeWarningLog>, warning: RuntimeWarning) {
    if let Some(log) = warnings {
        log.push(warning);
    }
}

/// Returns the entry count a page should report.
///
/// When the walk `exhausted` the chain and saw fewer entries than the dump
/// declared, the declared count is a lie: cap it to `observed` and warn once per
/// collection. An unreadable node counts as exhaustion here — callers treat
/// [`ChainStop::ReadFailed`](super::chain_walker::ChainStop::ReadFailed) the same
/// as [`ChainStop::Ended`](super::chain_walker::ChainStop::Ended), so a truncated
/// list caps and warns. This conflation is intentional: the warning is how a
/// mid-chain read failure surfaces. Any stop that may leave the chain live (page
/// full, cycle) leaves `declared` untouched.
pub(super) fn resolve_total_count(
    exhausted: bool,
    observed: u64,
    declared: u64,
    collection_id: u64,
    warnings: Option<&RuntimeWarningLog>,
) -> u64 {
    if exhausted && observed < declared {
        emit(
            warnings,
            RuntimeWarning::ChainShorterThanSize {
                collection_id,
                declared,
                observed,
            },
        );
        return observed;
    }
    declared
}

/// Converts an object ID to a `FieldValue`.
pub(super) fn id_to_field_value(id: u64, accessor: &dyn HprofAccessor) -> FieldValue {
    if id == 0 {
        return FieldValue::Null;
    }
    let meta = crate::engine_impl::resolve_object_metadata(accessor, id);
    FieldValue::ObjectRef {
        id,
        class_name: meta.class_name,
        entry_count: meta.entry_count,
        inline_value: meta.inline_value,
    }
}

/// Returns element byte size for a primitive array type.
pub(super) fn prim_elem_size(elem_type: u8) -> Option<usize> {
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
pub(super) fn decode_prim_value(elem_type: u8, bytes: &[u8]) -> FieldValue {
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
