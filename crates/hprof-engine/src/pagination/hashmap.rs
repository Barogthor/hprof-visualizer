//! HashMap, LinkedHashMap, TreeMap, ConcurrentHashMap,
//! and Hashtable pagination extractors.

use hprof_parser::RawInstance;

use super::chain_walker::{ChainStop, KvEntry, seek_to_checkpoint_node, walk_hashmap_chain};
use super::helpers::{
    paginate_kv_entries, preresolve_head_ids, preresolve_kv_page, resolve_total_count,
};
use super::skip_index::SkipCheckpoint;
use super::{PaginationContext, SkipIndex};
use crate::engine::CollectionPage;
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

    let SlotStart {
        checkpoint_index,
        start_slot,
        resume_node_id,
    } = resolve_slot_start(skip_index.as_deref(), offset, table_elements.len())?;

    preresolve_head_ids(accessor, &table_elements[start_slot..]);

    let adjusted_offset = offset - checkpoint_index;
    let target_count = adjusted_offset + limit;
    let mut visited = std::collections::HashSet::new();
    let Some(slots) = walk_slots(
        accessor,
        &table_elements,
        &walk,
        start_slot,
        checkpoint_index,
        target_count,
        resume_node_id,
        &mut visited,
        skip_index.as_deref_mut(),
    ) else {
        return extract_hash_map_full(accessor, &table_elements, &walk, skip_index);
    };

    finish_hash_map_page(
        accessor,
        &walk,
        slots,
        checkpoint_index,
        adjusted_offset,
        skip_index,
    )
}

/// Slot and node the HashMap walk should resume from.
struct SlotStart {
    /// Logical index of the first entry the resumed walk yields.
    checkpoint_index: usize,
    /// Table slot the walk begins at.
    start_slot: usize,
    /// Checkpoint node to seek to inside `start_slot`, if resuming.
    resume_node_id: Option<u64>,
}

/// Resolves the walk's starting position from the skip-index checkpoint.
///
/// Returns a slot-0 start when no usable checkpoint applies, or `None` when the
/// nearest checkpoint is the wrong variant (the caller must abort the page).
fn resolve_slot_start(
    skip_index: Option<&SkipIndex>,
    offset: usize,
    table_len: usize,
) -> Option<SlotStart> {
    let mut start = SlotStart {
        checkpoint_index: 0,
        start_slot: 0,
        resume_node_id: None,
    };
    if let Some(si) = skip_index
        && offset > 0
        && let Some((ci, cp)) = si.nearest_before(offset)
    {
        match cp {
            SkipCheckpoint::HashMapSlot {
                slot_index,
                node_id,
            } => {
                if *slot_index < table_len {
                    start.checkpoint_index = ci;
                    start.start_slot = *slot_index;
                    start.resume_node_id = Some(*node_id);
                }
            }
            _ => {
                dbg_log!("mismatched checkpoint variant in extract_hash_map");
                return None;
            }
        }
    }
    Some(start)
}

/// Outcome of walking a HashMap table's slots.
struct SlotWalk {
    /// Key-value entries gathered across the walked buckets.
    entries: Vec<KvEntry>,
    /// A cyclic bucket (corrupt metadata) was hit; blocks exhaustion. An
    /// unreadable node does NOT set this — it only truncates its own bucket.
    cycle_detected: bool,
    /// Every remaining slot was consumed before the page filled.
    slots_completed: bool,
}

/// Walks `table_elements[start_slot..]`, chaining each non-empty bucket via
/// [`walk_hashmap_chain`] until `target_count` entries are gathered or the table
/// ends.
///
/// `resume_node_id` seeks into the first bucket for a checkpoint resume; when
/// that seek fails the walk cannot continue and this returns `None`, signalling
/// the caller to restart with a full walk. `checkpoint_base` is the logical
/// index of the first gathered entry. Returns the [`SlotWalk`] outcome otherwise.
#[allow(clippy::too_many_arguments)]
fn walk_slots(
    accessor: &dyn HprofAccessor,
    table_elements: &[u64],
    walk: &MapWalk<'_>,
    start_slot: usize,
    checkpoint_base: usize,
    target_count: usize,
    resume_node_id: Option<u64>,
    visited: &mut std::collections::HashSet<u64>,
    mut skip_index: Option<&mut SkipIndex>,
) -> Option<SlotWalk> {
    let mut entries: Vec<KvEntry> = Vec::new();
    let mut cycle_detected = false;
    let mut slots_completed = true;
    let mut resume = resume_node_id;

    for (slot_rel, &slot_id) in table_elements[start_slot..].iter().enumerate() {
        let current_slot = start_slot + slot_rel;
        if slot_id == 0 {
            continue;
        }
        let mut node_id = slot_id;
        if let Some(target) = resume.take() {
            node_id = seek_to_checkpoint_node(accessor, node_id, target, visited);
            if node_id == 0 {
                return None;
            }
        }
        let (chain, stop) = walk_hashmap_chain(
            accessor,
            node_id,
            current_slot,
            walk.val_field_name,
            visited,
            skip_index.as_deref_mut(),
            checkpoint_base,
            entries.len(),
            target_count,
        );
        cycle_detected |= matches!(stop, ChainStop::CycleDetected);
        entries.extend(chain);
        if entries.len() >= target_count {
            slots_completed = false;
            break;
        }
    }
    Some(SlotWalk {
        entries,
        cycle_detected,
        slots_completed,
    })
}

/// Resolves the reported total, warns on truncation, and builds the page.
///
/// Shared tail of both HashMap walk paths. `checkpoint_base` is the logical
/// index of the first gathered entry (0 for a full walk) and `page_offset` is
/// the offset relative to that base.
fn finish_hash_map_page(
    accessor: &dyn HprofAccessor,
    walk: &MapWalk<'_>,
    slots: SlotWalk,
    checkpoint_base: usize,
    page_offset: usize,
    skip_index: Option<&mut SkipIndex>,
) -> Option<CollectionPage> {
    let exhausted = slots.slots_completed && !slots.cycle_detected;
    if exhausted && let Some(si) = skip_index {
        si.mark_complete();
    }
    let observed = (checkpoint_base + slots.entries.len()) as u64;
    let total_reported = resolve_total_count(
        exhausted,
        observed,
        walk.total,
        walk.collection_id,
        walk.warnings,
    );
    preresolve_kv_page(accessor, &slots.entries, page_offset, walk.limit);
    paginate_kv_entries(
        &slots.entries,
        total_reported,
        walk.total,
        page_offset,
        walk.limit,
        checkpoint_base,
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
    let mut visited = std::collections::HashSet::new();
    let slots = walk_slots(
        accessor,
        table_elements,
        walk,
        0,
        0,
        target_count,
        None,
        &mut visited,
        skip_index.as_deref_mut(),
    )?;
    finish_hash_map_page(accessor, walk, slots, 0, walk.offset, skip_index)
}
