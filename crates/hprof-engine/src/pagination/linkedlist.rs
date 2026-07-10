//! LinkedList pagination extractor.

use hprof_parser::RawInstance;

use super::PaginationContext;
use super::chain_walker::walk_linked_list_chain;
use super::helpers::resolve_total_count;
use super::skip_index::SkipCheckpoint;
use crate::engine::{CollectionPage, EntryInfo, FieldValue};
use crate::hprof_accessor::HprofAccessor;
use crate::resolvers::{decode_fields, extract_int, extract_obj_ref_id};

/// Walks `first` → `next` chain for LinkedList.
///
/// When a `SkipIndex` is provided and `offset > 0`,
/// resumes from the nearest checkpoint instead of
/// walking from the head. Records new checkpoints
/// during traversal for future page requests.
pub(super) fn extract_linked_list(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    let offset = ctx.offset;
    let limit = ctx.limit;
    let collection_id = ctx.collection_id;
    let warnings = ctx.warnings;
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

    let exhausted = final_node_id == 0;
    if exhausted && let Some(si) = skip_index {
        si.mark_complete();
    }

    let observed = (checkpoint_index + items.len()) as u64;
    let total_reported = resolve_total_count(exhausted, observed, total, collection_id, warnings);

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
            let batch = accessor.batch_find_instances(&obj_ids);
            accessor.insert_offset_batch(&batch.offsets);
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
        total_count: total_reported,
        offset: checkpoint_index + clamped_offset,
        has_more: !exhausted && (actual_end as u64) < total_reported,
    })
}
