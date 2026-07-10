//! HashMap, LinkedHashMap, TreeMap, ConcurrentHashMap,
//! and Hashtable pagination extractors.

use hprof_parser::RawInstance;

use super::chain_walker::{seek_to_checkpoint_node, walk_hashmap_chain};
use super::helpers::{
    paginate_kv_entries, preresolve_head_ids, preresolve_kv_page, resolve_total_count,
};
use super::skip_index::SkipCheckpoint;
use super::{PaginationContext, SkipIndex};
use crate::engine::{CollectionPage, FieldValue};
use crate::hprof_accessor::HprofAccessor;
use crate::resolvers::{decode_fields, extract_obj_ref_id, find_collection_size};
use crate::runtime_warning::RuntimeWarningLog;

/// Distinguishes standard HashMap from ConcurrentHashMap,
/// which uses different field names for node values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MapKind {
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

/// Parameters shared by the two HashMap walk paths, keeping
/// `extract_hash_map_full` under the argument-count lint.
struct MapWalk<'a> {
    /// Entry count declared by the map's `size` field.
    total: u64,
    offset: usize,
    limit: usize,
    /// `"value"` for HashMap, `"val"` for ConcurrentHashMap.
    val_field_name: &'a str,
    /// Carrier of the runtime warnings emitted for this page.
    collection_id: u64,
    warnings: Option<&'a RuntimeWarningLog>,
}

/// Walks `table` Node[] for HashMap / ConcurrentHashMap.
///
/// When a `SkipIndex` is provided and `offset > 0`,
/// resumes from the nearest checkpoint instead of walking
/// from slot 0. Records new checkpoints during traversal.
pub(super) fn extract_hash_map(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    map_kind: MapKind,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    let offset = ctx.offset;
    let limit = ctx.limit;
    let collection_id = ctx.collection_id;
    let warnings = ctx.warnings;
    let mut skip_index = ctx.skip_index;
    let fields = decode_fields(raw, accessor);

    let val_field_name = map_kind.val_field_name();
    let total = find_collection_size(&fields)?;
    let table_arr_id = extract_obj_ref_id(&fields, "table").filter(|id| *id != 0)?;
    let (_class_id, table_elements) = accessor.find_object_array(table_arr_id)?;
    let walk = MapWalk {
        total,
        offset,
        limit,
        val_field_name,
        collection_id,
        warnings,
    };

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

    preresolve_head_ids(accessor, &table_elements[start_slot..]);

    let adjusted_offset = offset - checkpoint_index;
    let target_count = adjusted_offset + limit;
    let mut all_entries: Vec<(FieldValue, FieldValue)> = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut aborted = false;
    let mut slots_completed = true;

    for (slot_rel, &slot_id) in table_elements[start_slot..].iter().enumerate() {
        let current_slot = start_slot + slot_rel;
        if slot_id == 0 {
            continue;
        }
        let mut node_id = slot_id;

        // Resume from checkpoint if needed
        if let Some(target) = resume_node_id.take() {
            node_id = seek_to_checkpoint_node(accessor, node_id, target, &mut visited);
            if node_id == 0 {
                return extract_hash_map_full(accessor, &table_elements, &walk, skip_index);
            }
        }

        let (chain, chain_aborted) = walk_hashmap_chain(
            accessor,
            node_id,
            current_slot,
            walk.val_field_name,
            &mut visited,
            skip_index.as_deref_mut(),
            checkpoint_index,
            all_entries.len(),
            target_count,
        );
        aborted |= chain_aborted;
        all_entries.extend(chain);

        if all_entries.len() >= target_count {
            slots_completed = false;
            break;
        }
    }

    let exhausted = slots_completed && !aborted;
    if exhausted && let Some(si) = skip_index {
        si.mark_complete();
    }

    let observed = (checkpoint_index + all_entries.len()) as u64;
    let total_reported = resolve_total_count(
        exhausted,
        observed,
        walk.total,
        walk.collection_id,
        walk.warnings,
    );

    preresolve_kv_page(accessor, &all_entries, adjusted_offset, limit);

    paginate_kv_entries(
        &all_entries,
        total_reported,
        adjusted_offset,
        limit,
        checkpoint_index,
        exhausted,
    )
}

/// Full walk fallback for HashMap when checkpoint resume
/// fails.
fn extract_hash_map_full(
    accessor: &dyn HprofAccessor,
    table_elements: &[u64],
    walk: &MapWalk<'_>,
    mut skip_index: Option<&mut SkipIndex>,
) -> Option<CollectionPage> {
    preresolve_head_ids(accessor, table_elements);

    let target_count = walk.offset + walk.limit;
    let mut all_entries: Vec<(FieldValue, FieldValue)> = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut aborted = false;
    let mut slots_completed = true;

    for (current_slot, &slot_id) in table_elements.iter().enumerate() {
        if slot_id == 0 {
            continue;
        }
        let (chain, chain_aborted) = walk_hashmap_chain(
            accessor,
            slot_id,
            current_slot,
            walk.val_field_name,
            &mut visited,
            skip_index.as_deref_mut(),
            0,
            all_entries.len(),
            target_count,
        );
        aborted |= chain_aborted;
        all_entries.extend(chain);
        if all_entries.len() >= target_count {
            slots_completed = false;
            break;
        }
    }

    let exhausted = slots_completed && !aborted;
    if exhausted && let Some(si) = skip_index {
        si.mark_complete();
    }

    let observed = all_entries.len() as u64;
    let total_reported = resolve_total_count(
        exhausted,
        observed,
        walk.total,
        walk.collection_id,
        walk.warnings,
    );

    preresolve_kv_page(accessor, &all_entries, walk.offset, walk.limit);
    paginate_kv_entries(
        &all_entries,
        total_reported,
        walk.offset,
        walk.limit,
        0,
        exhausted,
    )
}
