//! Chain-walking helpers for HashMap and LinkedList
//! traversal.
//!
//! Extracted from `pagination/mod.rs` to reduce function
//! length and nesting depth.

use std::collections::HashSet;
use std::ops::ControlFlow;

use crate::engine::{FieldInfo, FieldValue};
use crate::hprof_accessor::HprofAccessor;
use crate::resolvers::decode_fields;
use crate::resolvers::{extract_obj_ref_id, field_value};

use super::skip_index::{SkipCheckpoint, SkipIndex};

/// A single key-value entry collected during chain walk.
pub(super) type KvEntry = (FieldValue, FieldValue);

/// Why a chain walk stopped.
///
/// `ReadFailed` truncates only the current chain (for a HashMap the slot loop
/// still visits the remaining buckets, so the reachable map is fully seen),
/// whereas `CycleDetected` is corrupt metadata that leaves the collection
/// non-exhausted. `Halted` means the [`ChainSink`] asked to stop (page filled or
/// cancellation) — the chain may hold more.
pub(super) enum ChainStop {
    /// `next == 0`: the chain ended on its own.
    Ended,
    /// The sink returned `ControlFlow::Break`.
    Halted,
    /// A node could not be read; the chain is truncated here.
    ReadFailed,
    /// The chain revisits a node: corrupt metadata.
    CycleDetected,
}

/// Per-node visitor for [`walk_chain`].
///
/// `walk_chain` owns the traversal (cycle guard, reads, following `"next"`); the
/// sink owns what each node means — collecting entries, recording checkpoints,
/// counting, or honouring a cancel flag.
pub(super) trait ChainSink {
    /// Handles the node at `node_id` with its decoded `fields`. Returning
    /// [`ControlFlow::Break`] stops the walk with [`ChainStop::Halted`].
    fn on_node(&mut self, node_id: u64, fields: &[FieldInfo]) -> ControlFlow<()>;
}

/// Walks a `"next"`-linked node chain from `start`, invoking `sink` per node.
///
/// Cycle-safe: a node already in `visited` ends the walk as
/// [`ChainStop::CycleDetected`]. Reads each node via `read_instance`; a failed
/// read stops as [`ChainStop::ReadFailed`]. Returns why the walk stopped.
pub(super) fn walk_chain(
    accessor: &dyn HprofAccessor,
    start: u64,
    visited: &mut HashSet<u64>,
    sink: &mut dyn ChainSink,
) -> ChainStop {
    let mut node_id = start;
    loop {
        if node_id == 0 {
            return ChainStop::Ended;
        }
        if !visited.insert(node_id) {
            return ChainStop::CycleDetected;
        }
        let Some(raw) = accessor.read_instance(node_id) else {
            return ChainStop::ReadFailed;
        };
        let fields = decode_fields(&raw, accessor);
        if sink.on_node(node_id, &fields).is_break() {
            return ChainStop::Halted;
        }
        node_id = extract_obj_ref_id(&fields, "next").unwrap_or(0);
    }
}

/// Walks a single HashMap bucket chain starting from
/// `start_node_id`, collecting key-value entries.
///
/// Records skip-index checkpoints at each node. Stops
/// after `max_entries` are collected or the chain ends.
///
/// Returns the entries collected from this chain and the [`ChainStop`] reason
/// the walk halted; the caller uses it to tell a truncated bucket
/// ([`ChainStop::ReadFailed`], which still permits map exhaustion) from a
/// corrupt cycle ([`ChainStop::CycleDetected`], which does not).
#[allow(clippy::too_many_arguments)]
pub(super) fn walk_hashmap_chain(
    accessor: &dyn HprofAccessor,
    start_node_id: u64,
    current_slot: usize,
    val_field_name: &str,
    visited: &mut HashSet<u64>,
    mut skip_index: Option<&mut SkipIndex>,
    checkpoint_base: usize,
    entries_so_far: usize,
    max_entries: usize,
) -> (Vec<KvEntry>, ChainStop) {
    let mut result = Vec::new();
    let mut node_id = start_node_id;

    let stop = loop {
        if node_id == 0 {
            break ChainStop::Ended;
        }
        if !visited.insert(node_id) {
            break ChainStop::CycleDetected;
        }
        let Some(node_raw) = accessor.read_instance(node_id) else {
            break ChainStop::ReadFailed;
        };

        if let Some(si) = skip_index.as_deref_mut() {
            si.record(
                checkpoint_base + entries_so_far + result.len(),
                SkipCheckpoint::HashMapSlot {
                    slot_index: current_slot,
                    node_id,
                },
            );
        }

        let node_fields = decode_fields(&node_raw, accessor);

        let key = field_value(&node_fields, "key").unwrap_or(FieldValue::Null);
        if matches!(key, FieldValue::Null) {
            dbg_log!(
                "walk_hashmap_chain: node 0x{:X} \
                 missing 'key'",
                node_id
            );
        }
        let value = field_value(&node_fields, val_field_name).unwrap_or(FieldValue::Null);
        if matches!(value, FieldValue::Null) {
            dbg_log!(
                "walk_hashmap_chain: node 0x{:X} \
                 missing '{}'",
                node_id,
                val_field_name
            );
        }

        let next_opt = extract_obj_ref_id(&node_fields, "next");
        if next_opt.is_none() {
            dbg_log!(
                "walk_hashmap_chain: node 0x{:X} \
                 missing 'next'",
                node_id
            );
        }
        result.push((key, value));
        node_id = next_opt.unwrap_or(0);

        if entries_so_far + result.len() >= max_entries {
            break ChainStop::Halted;
        }
    };
    (result, stop)
}

/// Walks a HashMap chain to find a specific target node
/// (checkpoint resume).
///
/// Returns the target `node_id` if found, or 0 if the
/// chain ended before reaching it.
pub(super) fn seek_to_checkpoint_node(
    accessor: &dyn HprofAccessor,
    mut node_id: u64,
    target: u64,
    visited: &mut HashSet<u64>,
) -> u64 {
    while node_id != 0 && node_id != target {
        if !visited.insert(node_id) {
            break;
        }
        if let Some(nr) = accessor.read_instance(node_id) {
            let nf = decode_fields(&nr, accessor);
            node_id = extract_obj_ref_id(&nf, "next").unwrap_or(0);
        } else {
            node_id = 0;
        }
    }
    node_id
}

/// Walks a LinkedList node chain, collecting item values.
///
/// Returns the collected items and the final `node_id`
/// (0 if the chain ended normally).
pub(super) fn walk_linked_list_chain(
    accessor: &dyn HprofAccessor,
    mut node_id: u64,
    visited: &mut HashSet<u64>,
    mut skip_index: Option<&mut SkipIndex>,
    checkpoint_base: usize,
    max_entries: usize,
    max_iterations: usize,
) -> (Vec<FieldValue>, u64) {
    let mut items = Vec::new();
    let mut iterations: usize = 0;

    while node_id != 0 && items.len() < max_entries {
        if iterations >= max_iterations {
            break;
        }
        if !visited.insert(node_id) {
            break;
        }
        let Some(node_raw) = accessor.read_instance(node_id) else {
            node_id = 0;
            break;
        };

        if let Some(si) = skip_index.as_deref_mut() {
            si.record(
                checkpoint_base + items.len(),
                SkipCheckpoint::LinkedListNode { node_id },
            );
        }

        let node_fields = decode_fields(&node_raw, accessor);
        let item = field_value(&node_fields, "item").unwrap_or(FieldValue::Null);
        if matches!(item, FieldValue::Null) {
            dbg_log!(
                "walk_linked_list_chain: node 0x{:X} \
                 missing 'item'",
                node_id
            );
        }
        items.push(item);
        let next_opt = extract_obj_ref_id(&node_fields, "next");
        if next_opt.is_none() {
            dbg_log!(
                "walk_linked_list_chain: node 0x{:X} \
                 missing 'next'",
                node_id
            );
        }
        node_id = next_opt.unwrap_or(0);
        iterations += 1;
    }
    (items, node_id)
}
