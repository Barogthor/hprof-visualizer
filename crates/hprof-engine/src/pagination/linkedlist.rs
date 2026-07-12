//! LinkedList pagination extractor.

use std::collections::HashSet;
use std::ops::ControlFlow;

use hprof_parser::RawInstance;

use super::PaginationContext;
use super::chain_walker::{ChainSink, ChainStop, walk_chain};
use super::helpers::resolve_total_count;
use super::skip_index::{SkipCheckpoint, SkipIndex};
use crate::engine::{CollectionPage, EntryInfo, FieldInfo, FieldValue};
use crate::hprof_accessor::HprofAccessor;
use crate::resolvers::{decode_fields, extract_int, extract_obj_ref_id, field_value};
use crate::runtime_warning::{DegradedRegistry, RuntimeWarningLog};

/// Collects a LinkedList page: records a checkpoint at every node, keeps only the
/// items inside `[window_start, window_start + limit)`, and stops once the window
/// is filled. `seen` counts every node visited (window or not).
struct ListPageSink<'a> {
    window_start: usize,
    limit: usize,
    /// Max entries this walk may yield before it has produced everything the
    /// declared `size` allows (`declared - checkpoint_base`). Caps an over-long
    /// or cyclic chain to the declared count.
    max_entries: usize,
    checkpoint_base: usize,
    skip_index: Option<&'a mut SkipIndex>,
    items: Vec<FieldValue>,
    seen: usize,
    /// Set when the walk stopped because it reached `max_entries` rather than
    /// the window or a natural chain end. Read by the resume-cycle degrade
    /// check in `extract_linked_list`.
    reached_bound: bool,
}

impl ChainSink for ListPageSink<'_> {
    fn on_node(&mut self, node_id: u64, fields: &[FieldInfo]) -> ControlFlow<()> {
        if let Some(si) = self.skip_index.as_deref_mut() {
            si.record(
                self.checkpoint_base + self.seen,
                SkipCheckpoint::LinkedListNode { node_id },
            );
        }
        // `self.seen < self.max_entries` also gates the push: with `max_entries == 0`
        // (declared `size` 0 but a non-empty chain — corrupt metadata) a push before
        // the bound would materialise one entry the declared count forbids, giving
        // `entries.len() > total_count`.
        if self.seen >= self.window_start
            && self.items.len() < self.limit
            && self.seen < self.max_entries
        {
            let item = field_value(fields, "item").unwrap_or(FieldValue::Null);
            self.items.push(item);
        }
        self.seen += 1;
        let bound_hit = self.seen >= self.max_entries;
        if self.seen >= self.window_start + self.limit || bound_hit {
            // The window (or the declared-size bound) is reached. If this node is
            // also the true end of the chain (`next == 0`), let `walk_chain`
            // discover that on its next iteration instead of breaking here — a
            // free check (`fields` is already decoded) so an exactly-exhausting
            // page reports `ChainStop::Ended`, not `Halted`, and marks complete.
            // `reached_bound` is set only in this break arm: a natural end
            // (`next == 0`) at exactly the bound is the benign exactly-exhausting
            // case above, not a bound overrun.
            if extract_obj_ref_id(fields, "next").unwrap_or(0) != 0 {
                self.reached_bound = bound_hit;
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }
}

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
    let (offset, limit, collection_id) = (ctx.offset, ctx.limit, ctx.collection_id);
    let (warnings, degraded) = (ctx.warnings, ctx.degraded);
    let mut skip_index = ctx.skip_index;
    let fields = decode_fields(raw, accessor);
    let total = extract_int(&fields, "size").map(|v| v.max(0) as u64)?;
    let first = extract_obj_ref_id(&fields, "first").unwrap_or(0);
    let (node_id, checkpoint_index) = resolve_list_start(skip_index.as_deref(), offset, first)?;

    let adjusted_offset = offset - checkpoint_index;
    let max_entries = (total as usize).saturating_sub(checkpoint_index);
    let mut visited: HashSet<u64> = HashSet::new();
    let mut sink = ListPageSink {
        window_start: adjusted_offset,
        limit,
        max_entries,
        checkpoint_base: checkpoint_index,
        skip_index: skip_index.as_deref_mut(),
        items: Vec::new(),
        seen: 0,
        reached_bound: false,
    };
    let stop = walk_chain(accessor, node_id, &mut visited, &mut sink);
    let seen = sink.seen;
    let reached_bound = sink.reached_bound;
    let items = sink.items;

    // D3: a resumed walk (`checkpoint_index > 0`) that revisits a node or
    // overruns the declared bound means the checkpoint disagrees with `size` —
    // corrupt metadata. A from-head walk hitting the bound is the benign
    // over-long case (Task 2) and must NOT take this path, hence the guard.
    let corrupt = matches!(stop, ChainStop::CycleDetected) || reached_bound;
    if checkpoint_index > 0 && corrupt {
        return degrade_and_rewalk_list(
            accessor,
            raw,
            offset,
            limit,
            collection_id,
            warnings,
            degraded,
            skip_index,
        );
    }

    let exhausted = matches!(stop, ChainStop::Ended | ChainStop::ReadFailed);
    if exhausted && let Some(si) = skip_index {
        si.mark_complete();
    }
    let observed = (checkpoint_index + seen) as u64;
    // A from-head cycle (corrupt metadata that does not degrade — the resume
    // guard above only fires for `checkpoint_index > 0`) makes `declared`
    // untrustworthy. Cap the total to the observable acyclic prefix so `has_more`
    // reaches false and a `while has_more` client loop terminates (MAJ-2). Stay
    // silent: a later resume that re-enters the cycle degrades and emits
    // `DegradedCollection` — the established signal for cyclic corruption.
    let total_reported = if matches!(stop, ChainStop::CycleDetected) {
        observed.min(total)
    } else {
        resolve_total_count(exhausted, observed, total, collection_id, warnings)
    };

    let window_start = adjusted_offset.min(seen);
    preresolve_list_items(accessor, &items);

    let page_offset = checkpoint_index + window_start;
    let entries: Vec<EntryInfo> = items
        .into_iter()
        .enumerate()
        .map(|(i, value)| EntryInfo {
            index: page_offset + i,
            key: None,
            value,
        })
        .collect();
    let actual_end = page_offset + entries.len();

    Some(CollectionPage {
        entries,
        total_count: total_reported,
        offset: page_offset,
        // `total_reported` is already the truthful count (capped on exhaustion,
        // read failure, or cycle), so the offset predicate alone is correct: a
        // `!exhausted` gate would wrongly report "no more" for `limit == 0` at a
        // node that exactly ends the chain, though `offset < total` (MAJ-9).
        has_more: (actual_end as u64) < total_reported,
    })
}

/// Resolves the walk's starting node from the skip-index checkpoint.
///
/// Returns `(start_node_id, checkpoint_index)`, defaulting to `(first, 0)` when
/// no usable checkpoint applies, or `None` when the nearest checkpoint is the
/// wrong variant (the caller must abort the page).
fn resolve_list_start(
    skip_index: Option<&SkipIndex>,
    offset: usize,
    first: u64,
) -> Option<(u64, usize)> {
    let mut node_id = first;
    let mut checkpoint_index = 0;
    if let Some(si) = skip_index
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
    Some((node_id, checkpoint_index))
}

/// Batch pre-resolves uncached object-ref item IDs so downstream per-entry
/// lookups hit the offset cache.
fn preresolve_list_items(accessor: &dyn HprofAccessor, items: &[FieldValue]) {
    let obj_ids: Vec<u64> = items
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

/// D3: a resumed walk hit a cycle. Clear the stale checkpoints, record the
/// collection degraded (warn once), and re-walk from the head with no skip-index.
#[allow(clippy::too_many_arguments)]
fn degrade_and_rewalk_list(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    offset: usize,
    limit: usize,
    collection_id: u64,
    warnings: Option<&RuntimeWarningLog>,
    degraded: Option<&DegradedRegistry>,
    skip_index: Option<&mut SkipIndex>,
) -> Option<CollectionPage> {
    if let Some(si) = skip_index {
        si.clear();
    }
    if let Some(reg) = degraded
        && reg.mark(collection_id)
    {
        super::helpers::emit(
            warnings,
            crate::runtime_warning::RuntimeWarning::DegradedCollection { collection_id },
        );
    }
    let mut ctx = PaginationContext::new(offset, limit, None);
    ctx.collection_id = collection_id;
    let ctx = match warnings {
        Some(w) => ctx.with_warnings(w),
        None => ctx,
    };
    let ctx = match degraded {
        Some(reg) => ctx.with_degraded(reg),
        None => ctx,
    };
    extract_linked_list(accessor, raw, ctx)
}
