//! Chain-walking helpers for HashMap and LinkedList
//! traversal.
//!
//! Extracted from `pagination/mod.rs` to reduce function
//! length and nesting depth.

use std::collections::HashSet;

use hprof_parser::HprofFile;

use crate::engine::FieldValue;
use crate::engine_impl::Engine;
use crate::field_utils::{
    extract_obj_ref_id, field_value,
};
use crate::resolver::decode_fields;

use super::skip_index::{SkipCheckpoint, SkipIndex};

/// A single key-value entry collected during chain walk.
pub(super) type KvEntry = (FieldValue, FieldValue);

/// Walks a single HashMap bucket chain starting from
/// `start_node_id`, collecting key-value entries.
///
/// Records skip-index checkpoints at each node. Stops
/// after `max_entries` are collected or the chain ends.
/// Returns the entries collected from this chain.
pub(super) fn walk_hashmap_chain(
    hfile: &HprofFile,
    start_node_id: u64,
    current_slot: usize,
    val_field_name: &str,
    visited: &mut HashSet<u64>,
    mut skip_index: Option<&mut SkipIndex>,
    checkpoint_base: usize,
    entries_so_far: usize,
    max_entries: usize,
) -> Vec<KvEntry> {
    let mut result = Vec::new();
    let mut node_id = start_node_id;

    while node_id != 0 {
        if !visited.insert(node_id) {
            break;
        }
        let Some(node_raw) =
            Engine::read_instance_public(hfile, node_id)
        else {
            break;
        };

        if let Some(si) = skip_index.as_deref_mut() {
            si.record(
                checkpoint_base + entries_so_far
                    + result.len(),
                SkipCheckpoint::HashMapSlot {
                    slot_index: current_slot,
                    node_id,
                },
            );
        }

        let node_fields = decode_fields(
            &node_raw,
            &hfile.index,
            hfile.id_size(),
            hfile.records_bytes(),
        );

        let key = field_value(&node_fields, "key")
            .unwrap_or(FieldValue::Null);
        if matches!(key, FieldValue::Null) {
            dbg_log!(
                "walk_hashmap_chain: node 0x{:X} \
                 missing 'key'",
                node_id
            );
        }
        let value =
            field_value(&node_fields, val_field_name)
                .unwrap_or(FieldValue::Null);
        if matches!(value, FieldValue::Null) {
            dbg_log!(
                "walk_hashmap_chain: node 0x{:X} \
                 missing '{}'",
                node_id,
                val_field_name
            );
        }

        let next_opt =
            extract_obj_ref_id(&node_fields, "next");
        if next_opt.is_none() {
            dbg_log!(
                "walk_hashmap_chain: node 0x{:X} \
                 missing 'next'",
                node_id
            );
        }
        let next_id = next_opt.unwrap_or(0);
        result.push((key, value));
        node_id = next_id;

        if entries_so_far + result.len() >= max_entries {
            break;
        }
    }
    result
}

/// Walks a HashMap chain to find a specific target node
/// (checkpoint resume).
///
/// Returns the target `node_id` if found, or 0 if the
/// chain ended before reaching it.
pub(super) fn seek_to_checkpoint_node(
    hfile: &HprofFile,
    mut node_id: u64,
    target: u64,
    visited: &mut HashSet<u64>,
) -> u64 {
    while node_id != 0 && node_id != target {
        if !visited.insert(node_id) {
            break;
        }
        if let Some(nr) =
            Engine::read_instance_public(hfile, node_id)
        {
            let nf = decode_fields(
                &nr,
                &hfile.index,
                hfile.id_size(),
                hfile.records_bytes(),
            );
            node_id =
                extract_obj_ref_id(&nf, "next")
                    .unwrap_or(0);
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
    hfile: &HprofFile,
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
        let Some(node_raw) =
            Engine::read_instance_public(hfile, node_id)
        else {
            node_id = 0;
            break;
        };

        if let Some(si) = skip_index.as_deref_mut() {
            si.record(
                checkpoint_base + items.len(),
                SkipCheckpoint::LinkedListNode { node_id },
            );
        }

        let node_fields = decode_fields(
            &node_raw,
            &hfile.index,
            hfile.id_size(),
            hfile.records_bytes(),
        );
        let item = field_value(&node_fields, "item")
            .unwrap_or(FieldValue::Null);
        if matches!(item, FieldValue::Null) {
            dbg_log!(
                "walk_linked_list_chain: node 0x{:X} \
                 missing 'item'",
                node_id
            );
        }
        items.push(item);
        let next_opt =
            extract_obj_ref_id(&node_fields, "next");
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
