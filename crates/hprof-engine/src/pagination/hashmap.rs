//! `java.util.HashMap`, `java.util.LinkedHashMap`, and
//! `java.util.concurrent.ConcurrentHashMap` pagination extractors.
//!
//! Dispatched to by fully package-qualified class name; a homonymous
//! user class (e.g. `com.acme.HashMap`) is never routed here.

use std::collections::HashSet;
use std::ops::ControlFlow;

use hprof_parser::RawInstance;

use super::chain_walker::{ChainSink, ChainStop, KvEntry, seek_to_checkpoint_node, walk_chain};
use super::helpers::{preresolve_head_ids, preresolve_kv_page, resolve_total_count};
use super::skip_index::SkipCheckpoint;
use super::{PaginationContext, SkipIndex};
use crate::engine::{CollectionPage, EntryInfo, FieldInfo, FieldValue};
use crate::hprof_accessor::HprofAccessor;
use crate::resolvers::{decode_fields, extract_obj_ref_id, field_value, find_collection_size};
use crate::runtime_warning::{DegradedRegistry, RuntimeWarningLog};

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
    /// Registry of collections with corrupt (cyclic) metadata. `None` in unit
    /// tests that do not exercise degradation.
    degraded: Option<&'a DegradedRegistry>,
}

/// Collects a HashMap page across bucket walks: records a checkpoint at every
/// node, keeps only key/value pairs inside the window, and stops once the window
/// is filled. `current_slot` is updated by the caller before each bucket.
struct MapPageSink<'a> {
    window_start: usize,
    limit: usize,
    /// `declared - checkpoint_base`: the map's `size` bounds total entries so an
    /// over-long or cyclic table caps at the declared count.
    max_entries: usize,
    checkpoint_base: usize,
    val_field_name: &'a str,
    current_slot: usize,
    /// Absolute index of the table's last non-empty slot, precomputed once by
    /// `walk_slots`. `None` only if the table holds no data (unreachable here,
    /// since `on_node` only runs for a non-empty slot's chain).
    last_nonempty_slot: Option<usize>,
    skip_index: Option<&'a mut SkipIndex>,
    entries: Vec<KvEntry>,
    seen: usize,
    /// Set when the walk stopped because it reached `max_entries` rather than
    /// the window. Read by the resume-cycle degrade check in
    /// `extract_hash_map`.
    reached_bound: bool,
}

impl ChainSink for MapPageSink<'_> {
    fn on_node(&mut self, node_id: u64, fields: &[FieldInfo]) -> ControlFlow<()> {
        if let Some(si) = self.skip_index.as_deref_mut() {
            si.record(
                self.checkpoint_base + self.seen,
                SkipCheckpoint::HashMapSlot {
                    slot_index: self.current_slot,
                    node_id,
                },
            );
        }
        // `self.seen < self.max_entries` also gates the PUSH, not just the break:
        // with `max_entries == 0` (declared `size` 0 but the chain is non-empty —
        // corrupt metadata) a push-then-break would materialise one entry the
        // declared count forbids, yielding `entries.len() > total_count`.
        if self.seen >= self.window_start
            && self.entries.len() < self.limit
            && self.seen < self.max_entries
        {
            let key = field_value(fields, "key").unwrap_or(FieldValue::Null);
            let value = field_value(fields, self.val_field_name).unwrap_or(FieldValue::Null);
            self.entries.push((key, value));
        }
        self.seen += 1;
        let bound_hit = self.seen >= self.max_entries;
        if self.seen >= self.window_start + self.limit || bound_hit {
            // A HashMap's "next" only chains nodes *within* one bucket, unlike
            // LinkedList's single `next` chain spanning the whole structure. So
            // the natural-end peek this mirrors from `ListPageSink` needs a second
            // condition: this bucket ending (`next == 0`) only means the *table*
            // has ended if no later slot still holds data. Without that check, an
            // ordinary windowed page that happens to fill on a single-node bucket
            // (the common case) would read on into every later bucket looking for
            // a natural end, silently turning a partial page into a full walk and
            // flipping `has_more` to false.
            let bucket_ends_here = extract_obj_ref_id(fields, "next").unwrap_or(0) == 0;
            let table_ends_here = self
                .last_nonempty_slot
                .is_none_or(|last| self.current_slot >= last);
            if !(bucket_ends_here && table_ends_here) {
                self.reached_bound = bound_hit;
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }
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
        degraded: ctx.degraded,
    };

    let SlotStart {
        checkpoint_index,
        start_slot,
        resume_node_id,
    } = resolve_slot_start(skip_index.as_deref(), offset, table_elements.len())?;

    preresolve_head_ids(accessor, &table_elements[start_slot..]);

    let adjusted_offset = offset - checkpoint_index;
    let mut visited: HashSet<u64> = HashSet::new();
    let Some(slots) = walk_slots(
        accessor,
        &table_elements,
        &walk,
        start_slot,
        checkpoint_index,
        adjusted_offset,
        resume_node_id,
        &mut visited,
        skip_index.as_deref_mut(),
    ) else {
        return extract_hash_map_full(accessor, &table_elements, &walk, skip_index);
    };

    // D3: a resumed walk (`checkpoint_index > 0`) that revisits a node or
    // overruns the declared bound means the checkpoint disagrees with `size` —
    // corrupt metadata. The re-walk below passes `skip_index: None`, so its
    // `resolve_slot_start` always returns `checkpoint_index == 0`, which keeps
    // this guard false and prevents re-entry: recursion depth is exactly 1. A
    // from-head bucket cycle simply sets `cycle_detected` and is reported as
    // non-exhausted (unchanged L1 behaviour), matching the LinkedList guard.
    if checkpoint_index > 0 && (slots.cycle_detected || slots.reached_bound) {
        return degrade_and_rewalk_map(accessor, raw, map_kind, &walk, skip_index);
    }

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
    /// Window-only key/value entries (`[window_start, window_start + limit)`).
    entries: Vec<KvEntry>,
    /// Every node visited across all walked buckets (window or discarded).
    seen: usize,
    /// A cyclic bucket (corrupt metadata) was hit; blocks exhaustion. An
    /// unreadable node does NOT set this — it only truncates its own bucket.
    cycle_detected: bool,
    /// Every remaining slot was consumed before the window filled.
    slots_completed: bool,
    /// The declared-size bound (`max_entries`) was reached without the chain
    /// ending. Read by the resume-cycle degrade check in `extract_hash_map`.
    reached_bound: bool,
}

/// Walks `table_elements[start_slot..]`, chaining each non-empty bucket via
/// [`walk_chain`] until the window is filled or the table ends.
///
/// `resume_node_id` seeks into the first bucket for a checkpoint resume; when that
/// seek fails the walk cannot continue and this returns `None`, signalling the
/// caller to restart with a full walk. `window_start`/`limit` bound the entries
/// kept; `checkpoint_base` is the logical index of the first node visited.
#[allow(clippy::too_many_arguments)]
fn walk_slots(
    accessor: &dyn HprofAccessor,
    table_elements: &[u64],
    walk: &MapWalk<'_>,
    start_slot: usize,
    checkpoint_base: usize,
    window_start: usize,
    resume_node_id: Option<u64>,
    visited: &mut HashSet<u64>,
    skip_index: Option<&mut SkipIndex>,
) -> Option<SlotWalk> {
    let max_entries = (walk.total as usize).saturating_sub(checkpoint_base);
    let last_nonempty_slot = table_elements.iter().rposition(|&id| id != 0);
    let mut sink = MapPageSink {
        window_start,
        limit: walk.limit,
        max_entries,
        checkpoint_base,
        val_field_name: walk.val_field_name,
        current_slot: start_slot,
        last_nonempty_slot,
        skip_index,
        entries: Vec::new(),
        seen: 0,
        reached_bound: false,
    };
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
        sink.current_slot = current_slot;
        let stop = walk_chain(accessor, node_id, visited, &mut sink);
        cycle_detected |= matches!(stop, ChainStop::CycleDetected);
        if matches!(stop, ChainStop::Halted) {
            slots_completed = false;
            break;
        }
    }

    Some(SlotWalk {
        entries: sink.entries,
        seen: sink.seen,
        cycle_detected,
        slots_completed,
        reached_bound: sink.reached_bound,
    })
}

/// Resolves the reported total, warns on truncation, and builds the page from the
/// window the sink kept.
///
/// `checkpoint_base` is the logical index of the first node visited (0 for a full
/// walk); `window_start` is the offset relative to that base.
fn finish_hash_map_page(
    accessor: &dyn HprofAccessor,
    walk: &MapWalk<'_>,
    slots: SlotWalk,
    checkpoint_base: usize,
    window_start: usize,
    skip_index: Option<&mut SkipIndex>,
) -> Option<CollectionPage> {
    let exhausted = slots.slots_completed && !slots.cycle_detected;
    if exhausted && let Some(si) = skip_index {
        si.mark_complete();
    }
    let observed = (checkpoint_base + slots.seen) as u64;
    // A cyclic bucket (corrupt metadata) makes `declared` untrustworthy: cap the
    // total to the observable entries so `has_more` reaches false and a
    // `while has_more` client loop terminates (MAJ-2). `cycle_detected` never sets
    // `exhausted`, so the map is not marked complete on a cycle. Stay silent — a
    // resume that re-enters the cycle degrades and emits `DegradedCollection`.
    let total_reported = if slots.cycle_detected {
        observed.min(walk.total)
    } else {
        resolve_total_count(
            exhausted,
            observed,
            walk.total,
            walk.collection_id,
            walk.warnings,
        )
    };

    preresolve_kv_page(accessor, &slots.entries, 0, walk.limit);

    let clamped_start = window_start.min(slots.seen);
    let page_offset = checkpoint_base + clamped_start;
    let entries: Vec<EntryInfo> = slots
        .entries
        .into_iter()
        .enumerate()
        .map(|(i, (k, v))| EntryInfo {
            index: page_offset + i,
            key: Some(k),
            value: v,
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
        // single-node table that exactly ends, though `offset < total` (MAJ-9).
        has_more: (actual_end as u64) < total_reported,
    })
}

/// Full-walk fallback for HashMap when a checkpoint resume fails.
///
/// The stale checkpoints led the resume to a node that could not be reached, so
/// clear them and re-walk from slot 0 with a fresh `visited` (ENG-06).
fn extract_hash_map_full(
    accessor: &dyn HprofAccessor,
    table_elements: &[u64],
    walk: &MapWalk<'_>,
    mut skip_index: Option<&mut SkipIndex>,
) -> Option<CollectionPage> {
    if let Some(si) = skip_index.as_deref_mut() {
        si.clear();
    }
    preresolve_head_ids(accessor, table_elements);

    let mut visited: HashSet<u64> = HashSet::new();
    let slots = walk_slots(
        accessor,
        table_elements,
        walk,
        0,
        0,
        walk.offset,
        None,
        &mut visited,
        skip_index.as_deref_mut(),
    )?;
    finish_hash_map_page(accessor, walk, slots, 0, walk.offset, skip_index)
}

/// D3 for HashMap: clear checkpoints, mark degraded (warn once), re-walk from
/// slot 0 with no skip-index.
fn degrade_and_rewalk_map(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    map_kind: MapKind,
    walk: &MapWalk<'_>,
    skip_index: Option<&mut SkipIndex>,
) -> Option<CollectionPage> {
    if let Some(si) = skip_index {
        si.clear();
    }
    if let Some(reg) = walk.degraded
        && reg.mark(walk.collection_id)
    {
        super::helpers::emit(
            walk.warnings,
            crate::runtime_warning::RuntimeWarning::DegradedCollection {
                collection_id: walk.collection_id,
            },
        );
    }
    let mut ctx = PaginationContext::new(walk.offset, walk.limit, None);
    ctx.collection_id = walk.collection_id;
    let ctx = match walk.warnings {
        Some(w) => ctx.with_warnings(w),
        None => ctx,
    };
    let ctx = match walk.degraded {
        Some(reg) => ctx.with_degraded(reg),
        None => ctx,
    };
    extract_hash_map(accessor, raw, map_kind, ctx)
}
