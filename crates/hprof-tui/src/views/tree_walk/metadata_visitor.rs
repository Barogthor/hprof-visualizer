//! [`MetadataVisitor`] — the metadata consumer of [`walk_tree`](super::walk_tree).
//!
//! Accumulates the favorites-panel `RowMetadata` — `row_count` plus the four
//! per-row lookup maps (`kind_map`, `sentinel_map`, `field_row_map`,
//! `path_map`) — reproducing `favorites_panel::MetadataCollector`'s output
//! row-for-row. It is the THIRD [`TreeVisitor`] wired onto the unified
//! walker (TUI-04/05), after [`CursorCollector`](super::CursorCollector) and
//! [`ItemRenderer`](super::ItemRenderer).
//!
//! Scope: `WalkMode::Snapshot` only (favorites are frozen, pinned
//! snapshots). Unlike its siblings, this visitor needs no independent
//! phase/hidden resolution of its own — `walk_tree` already bakes
//! `local_collapsed` into [`TreeNode::phase`] and `hidden_fields` /
//! `show_hidden` into [`TreeNode::hidden`] before calling `visit`, so the
//! visitor's only remaining job is bookkeeping: deciding whether a row is
//! *toggleable* (has captured data, so it gets a path + `kind_map` entry)
//! and reconstructing the exact `HideKey` a row corresponds to.
//!
//! `MetadataCollector::sentinel_map` (`ChunkSentinelMap`) is never populated
//! by the legacy collector for any snapshot shape today — it is a stub kept
//! for a not-yet-built chunk-continuation feature (confirmed by
//! `app::tests::favorites_snapshot_hides_unloaded_chunk_sentinels`, which
//! asserts `current_chunk_sentinel()` is always `None` in snapshot mode).
//! `MetadataVisitor` mirrors that faithfully: it never inserts into
//! `sentinel_map` either, so `NodeKind::ChunkHeader` needed no payload
//! enrichment — the "likely payload gap" the task brief anticipated for it
//! turned out not to exist.
//!
//! `NodeKind::Field` DID need enrichment: the legacy `HideKey::Field`
//! requires `parent_id` (the id of the object owning the field list), which
//! the walker computed locally in `walk_fields`/`walk_visible_field` but
//! never attached to the emitted node. Task 4.1 added it as the node's
//! third payload field (`Field(&FieldInfo, usize, u64)`), additive only —
//! `CursorCollector` and `ItemRenderer` match it with `..`/`_` and are
//! unaffected (see the task report for the cursor/render regression proof).
//!
//! `MetadataVisitor` is validated here by the golden-equality oracle
//! (below) but, per Task 4.1's scope, not yet wired into the favorites panel
//! — that is Task 4.2, which also deletes `MetadataCollector`. Until then
//! nothing outside this module's own tests constructs it, hence the
//! module-wide `dead_code` allow.
#![allow(dead_code)]

use std::collections::HashMap;

use hprof_engine::{EntryInfo, FieldInfo, FieldValue, VariableInfo, VariableValue};

use crate::favorites::HideKey;
use crate::views::stack_view::{ExpansionPhase, NavigationPath};

use super::{NodeKind, TreeData, TreeNode, TreeVisitor};

type RowKindMap = HashMap<usize, (u64, bool)>;
type ChunkSentinelMap = HashMap<usize, (u64, usize)>;
type FieldRowMap = HashMap<usize, (HideKey, bool)>;
type PathMap = Vec<Option<NavigationPath>>;
type RowMetadata = (usize, RowKindMap, ChunkSentinelMap, FieldRowMap, PathMap);

/// Accumulates one favorites-panel row's worth of metadata per visited node.
///
/// `row_count` starts at a caller-supplied offset (mirroring
/// `MetadataCollector::new`'s own `row_count` parameter) so a favorites-panel
/// caller can reserve header/truncated-warning rows ahead of the walk
/// without any post-hoc renumbering of `kind_map`/`field_row_map` keys —
/// only `path_map` needs the caller to prepend `None` placeholders for those
/// reserved rows afterward, exactly as `collect_row_metadata` does today.
pub(crate) struct MetadataVisitor<'a> {
    data: &'a TreeData<'a>,
    row_count: usize,
    kind_map: RowKindMap,
    sentinel_map: ChunkSentinelMap,
    field_row_map: FieldRowMap,
    path_map: PathMap,
}

impl<'a> MetadataVisitor<'a> {
    /// Creates a visitor whose first pushed row is numbered `start_row`.
    pub(crate) fn new(data: &'a TreeData<'a>, start_row: usize) -> Self {
        Self {
            data,
            row_count: start_row,
            kind_map: HashMap::new(),
            sentinel_map: HashMap::new(),
            field_row_map: HashMap::new(),
            path_map: Vec::new(),
        }
    }

    /// Consumes the visitor, returning the accumulated metadata.
    pub(crate) fn into_parts(self) -> RowMetadata {
        (
            self.row_count,
            self.kind_map,
            self.sentinel_map,
            self.field_row_map,
            self.path_map,
        )
    }

    /// Reserves the next row index, recording its path (or `None` for a
    /// non-toggleable / hidden-placeholder row). Ports `MetadataCollector::push_row`.
    fn push_row(&mut self, path: Option<NavigationPath>) -> usize {
        let row = self.row_count;
        self.row_count += 1;
        self.path_map.push(path);
        row
    }

    /// Whether `id` has any captured data — instance fields, static fields,
    /// or (when paired with a `Some` `entry_count`) collection chunks. Ports
    /// `MetadataCollector::resolve_at_path`'s toggle decision exactly,
    /// including its collection-only use of `collection_chunks`: a ref with
    /// `entry_count: None` never counts a `collection_chunks` hit, since the
    /// legacy code never observed one to consult in that branch.
    fn is_toggleable(&self, id: u64, entry_count: Option<u64>) -> bool {
        let is_collection = entry_count.is_some() && self.data.collection_chunks.contains_key(&id);
        is_collection
            || self.data.object_fields.contains_key(&id)
            || self.data.object_static_fields.contains_key(&id)
    }

    /// Shared row-push for `Var`/`Field`/`Entry`: reserves the row (with a
    /// path only when toggleable) and records `kind_map` when toggleable.
    /// `node.phase` is safe to reuse directly for the `is_collapsed` flag —
    /// whenever toggleable is true, `walk_tree`'s Snapshot phase resolution
    /// reduces to the same `local_collapsed`-only check `phase_for_path` used.
    fn push_toggleable_row(&mut self, node: &TreeNode<'_>, entry_count: Option<u64>) -> usize {
        let toggleable = node
            .object_id
            .is_some_and(|id| self.is_toggleable(id, entry_count));
        let row = self.push_row(toggleable.then(|| node.path.clone()));
        if toggleable && let Some(id) = node.object_id {
            self.kind_map
                .insert(row, (id, matches!(node.phase, ExpansionPhase::Collapsed)));
        }
        row
    }

    fn visit_var(&mut self, node: &TreeNode<'_>, var: &VariableInfo, idx: usize) {
        let entry_count = match &var.value {
            VariableValue::ObjectRef { entry_count, .. } => *entry_count,
            VariableValue::Null => None,
        };
        let row = self.push_toggleable_row(node, entry_count);
        self.field_row_map.insert(row, (HideKey::Var(idx), false));
    }

    fn visit_field(&mut self, node: &TreeNode<'_>, field: &FieldInfo, idx: usize, parent_id: u64) {
        let entry_count = match &field.value {
            FieldValue::ObjectRef { entry_count, .. } => *entry_count,
            _ => None,
        };
        let row = self.push_toggleable_row(node, entry_count);
        let hide_key = HideKey::Field {
            parent_id,
            field_idx: idx,
        };
        self.field_row_map.insert(row, (hide_key, false));
    }

    fn visit_entry(&mut self, node: &TreeNode<'_>, entry: &EntryInfo) {
        let entry_count = match &entry.value {
            FieldValue::ObjectRef { entry_count, .. } => *entry_count,
            _ => None,
        };
        self.push_toggleable_row(node, entry_count);
    }

    /// Ports `MetadataCollector::hidden_field_skip`'s placeholder branch: a
    /// `▪ [hidden: …]` row always has `path = None` and a `field_row_map`
    /// entry with `is_hidden = true`. Only `Var`/`Field` can be hidden (the
    /// only two kinds the walker ever calls `emit_hidden` for).
    fn visit_hidden(&mut self, node: &TreeNode<'_>) {
        let hide_key = match &node.kind {
            NodeKind::Var(_, idx) => HideKey::Var(*idx),
            NodeKind::Field(_, idx, parent_id) => HideKey::Field {
                parent_id: *parent_id,
                field_idx: *idx,
            },
            _ => return,
        };
        let row = self.push_row(None);
        self.field_row_map.insert(row, (hide_key, true));
    }
}

impl TreeVisitor for MetadataVisitor<'_> {
    fn visit(&mut self, node: &TreeNode<'_>) {
        if node.hidden {
            self.visit_hidden(node);
            return;
        }
        match &node.kind {
            // `walk_tree`'s leading `Frame` row (`TreeRoot::Frame` walks
            // only) has no `MetadataCollector` counterpart: legacy
            // `collect_frame_rows` iterates straight into variables with no
            // placeholder row for the frame header itself. Unlike
            // `ItemRenderer`'s render-oracle (where the caller strips the
            // rendered header row post-hoc), the metadata oracle has no such
            // post-hoc slice — so this row must never be pushed at all, not
            // merely discarded after the fact.
            NodeKind::Frame { .. } => {}
            NodeKind::Var(var, idx) => self.visit_var(node, var, *idx),
            NodeKind::Field(field, idx, parent_id) => {
                self.visit_field(node, field, *idx, *parent_id)
            }
            NodeKind::Entry(entry) => self.visit_entry(node, entry),
            // Cyclic markers, chunk-section headers, and the inert rows below
            // all reserve one row with no metadata — `MetadataCollector`
            // never assigns them a path, a `kind_map`, or a `field_row_map`
            // entry (the cyclic branch discards its own `hide_key`; see the
            // task report for the traced legacy control flow).
            NodeKind::Cyclic { .. }
            | NodeKind::ChunkHeader { .. }
            | NodeKind::NoFields
            | NodeKind::NoLocals => {
                self.push_row(None);
            }
            // Unreachable when walked with `WalkMode::Snapshot`: the
            // `[static fields]` section is always omitted
            // (`WalkCtx::omit_static_section`), so `StaticHeader`/`Static`/
            // `Overflow` never fire; `Loading`/`Failed` never arise from
            // Snapshot's phase resolution; `NoFrames` is only synthesised by
            // the flat-list adapter, never by the walker. Kept for match
            // exhaustiveness with the same inert, no-metadata treatment.
            NodeKind::StaticHeader
            | NodeKind::Static(..)
            | NodeKind::Overflow { .. }
            | NodeKind::Loading
            | NodeKind::NoFrames => {
                self.push_row(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! Golden-equality oracle (Task 4.1): for each pinned-snapshot shape,
    //! `walk_tree` + [`MetadataVisitor`] — wrapped with the exact same
    //! header/truncated-prefix and separator-suffix logic
    //! `collect_row_metadata` applies around `MetadataCollector` — must
    //! produce a `RowMetadata` (`row_count`, all four maps, `path_map`)
    //! IDENTICAL to `collect_row_metadata`'s own output for the same
    //! [`PinnedItem`]. This exact equality is what lets Task 4.2 delete
    //! `MetadataCollector` and the `debug_assert_eq!` re-render checks safely.

    use std::collections::{HashMap, HashSet};

    use hprof_engine::{
        CollectionPage, EntryInfo, FieldInfo, FieldValue, VariableInfo, VariableValue,
    };

    use super::*;
    use crate::favorites::{PinKey, PinnedItem, PinnedSnapshot};
    use crate::views::favorites_panel::collect_row_metadata;
    use crate::views::stack_view::{
        ChunkState, CollectionChunks, FrameId, NavigationPathBuilder, ThreadId, VarIdx,
    };
    use crate::views::tree_render::TreeRoot;
    use crate::views::tree_walk::{WalkMode, walk_tree};

    fn a_key() -> PinKey {
        PinKey {
            thread_id: ThreadId(1),
            thread_name: "main".to_string(),
            nav_path: NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build(),
        }
    }

    /// Runs `MetadataVisitor` over `root`, then re-applies
    /// `collect_row_metadata`'s own prefix (header + truncated warning) and
    /// suffix (separator) wrapping, producing output directly comparable to
    /// the legacy function's return value.
    #[allow(clippy::too_many_arguments)]
    fn walked_metadata(
        root: TreeRoot<'_>,
        object_fields: &HashMap<u64, Vec<FieldInfo>>,
        object_static_fields: &HashMap<u64, Vec<FieldInfo>>,
        collection_chunks: &HashMap<u64, CollectionChunks>,
        local_collapsed: &HashSet<NavigationPath>,
        hidden_fields: &HashSet<HideKey>,
        show_hidden: bool,
        truncated: bool,
    ) -> RowMetadata {
        let start_count = 1 + usize::from(truncated);
        let errors = HashMap::new();
        let phases = HashMap::new();
        let data = TreeData {
            object_fields,
            object_static_fields,
            collection_chunks,
            object_errors: &errors,
            object_phases: &phases,
        };
        let mode = WalkMode::Snapshot {
            local_collapsed,
            hidden_fields,
            show_hidden,
        };
        let mut visitor = MetadataVisitor::new(&data, start_count);
        walk_tree(root, &data, mode, &mut visitor);
        let (rc, km, sm, fm, mut pm) = visitor.into_parts();
        let mut aligned = vec![None; start_count];
        aligned.append(&mut pm);
        let row_count = rc + 1; // trailing separator row
        aligned.push(None);
        (row_count, km, sm, fm, aligned)
    }

    /// Computes `MetadataVisitor`'s output for `item`, dispatching on its
    /// snapshot shape exactly as `collect_row_metadata` does.
    fn walked_metadata_for_item(item: &PinnedItem) -> RowMetadata {
        match &item.snapshot {
            PinnedSnapshot::Frame {
                variables,
                object_fields,
                object_static_fields,
                collection_chunks,
                truncated,
            } => walked_metadata(
                TreeRoot::Frame {
                    vars: variables,
                    frame_id: 0,
                },
                object_fields,
                object_static_fields,
                collection_chunks,
                &item.local_collapsed,
                &item.hidden_fields,
                item.show_hidden,
                *truncated,
            ),
            PinnedSnapshot::Subtree {
                root_id,
                object_fields,
                object_static_fields,
                collection_chunks,
                truncated,
            } => walked_metadata(
                TreeRoot::Subtree { root_id: *root_id },
                object_fields,
                object_static_fields,
                collection_chunks,
                &item.local_collapsed,
                &item.hidden_fields,
                item.show_hidden,
                *truncated,
            ),
            // `collect_row_metadata`'s own fallback: header + one content row
            // + separator, no maps — nothing for the walker to reproduce.
            PinnedSnapshot::Primitive { .. } | PinnedSnapshot::UnexpandedRef { .. } => (
                3,
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                vec![None, None, None],
            ),
        }
    }

    /// The oracle: asserts `MetadataVisitor`'s (wrapped) output equals
    /// `collect_row_metadata`'s legacy output, field by field for a precise
    /// failure message, then as a whole tuple as the final gate.
    fn assert_matches_legacy(item: &PinnedItem) {
        let legacy = collect_row_metadata(item);
        let walked = walked_metadata_for_item(item);
        assert_eq!(walked.0, legacy.0, "row_count mismatch");
        assert_eq!(walked.1, legacy.1, "kind_map mismatch");
        assert_eq!(walked.2, legacy.2, "sentinel_map mismatch");
        assert_eq!(walked.3, legacy.3, "field_row_map mismatch");
        assert_eq!(walked.4, legacy.4, "path_map mismatch");
        assert_eq!(walked, legacy, "full RowMetadata mismatch");
    }

    fn ref_field(name: &str, id: u64) -> FieldInfo {
        FieldInfo {
            name: name.to_string(),
            value: FieldValue::ObjectRef {
                id,
                class_name: "com.acme.Node".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }
    }

    fn int_field(name: &str, v: i32) -> FieldInfo {
        FieldInfo {
            name: name.to_string(),
            value: FieldValue::Int(v),
        }
    }

    #[test]
    fn object_subtree_matches_legacy() {
        let mut object_fields = HashMap::new();
        object_fields.insert(10u64, vec![int_field("x", 1), ref_field("child", 20)]);
        object_fields.insert(20u64, vec![int_field("y", 2)]);
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Subtree {
                root_id: 10,
                object_fields,
                object_static_fields: HashMap::new(),
                collection_chunks: HashMap::new(),
                truncated: false,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
    }

    #[test]
    fn collection_subtree_matches_legacy() {
        let mut chunks = HashMap::new();
        chunks.insert(
            500u64,
            CollectionChunks {
                total_count: 2,
                eager_page: Some(CollectionPage {
                    entries: vec![
                        EntryInfo {
                            index: 0,
                            key: None,
                            value: FieldValue::Int(7),
                        },
                        EntryInfo {
                            index: 1,
                            key: None,
                            value: FieldValue::Int(8),
                        },
                    ],
                    total_count: 2,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: HashMap::new(),
            },
        );
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Subtree {
                root_id: 500,
                object_fields: HashMap::new(),
                object_static_fields: HashMap::new(),
                collection_chunks: chunks,
                truncated: false,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
    }

    #[test]
    fn collection_object_entry_matches_legacy() {
        let mut object_fields = HashMap::new();
        object_fields.insert(
            600u64,
            vec![int_field("secret", 1), int_field("visible", 2)],
        );
        let mut chunks = HashMap::new();
        chunks.insert(
            500u64,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 600,
                            class_name: "com.acme.Node".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: HashMap::new(),
            },
        );
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Subtree {
                root_id: 500,
                object_fields,
                object_static_fields: HashMap::new(),
                collection_chunks: chunks,
                truncated: false,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
    }

    #[test]
    fn hidden_fields_both_show_hidden_values_match_legacy() {
        let mut object_fields = HashMap::new();
        object_fields.insert(10u64, vec![int_field("secret", 1), int_field("visible", 2)]);
        let mut hidden = HashSet::new();
        hidden.insert(HideKey::Field {
            parent_id: 10,
            field_idx: 0,
        });
        for show_hidden in [false, true] {
            let item = PinnedItem {
                thread_name: "main".to_string(),
                frame_label: "Foo.bar()".to_string(),
                item_label: "var[0]".to_string(),
                snapshot: PinnedSnapshot::Subtree {
                    root_id: 10,
                    object_fields: object_fields.clone(),
                    object_static_fields: HashMap::new(),
                    collection_chunks: HashMap::new(),
                    truncated: false,
                },
                local_collapsed: HashSet::new(),
                hidden_fields: hidden.clone(),
                show_hidden,
                key: a_key(),
            };
            assert_matches_legacy(&item);
        }
    }

    #[test]
    fn hidden_var_both_show_hidden_values_match_legacy() {
        for show_hidden in [false, true] {
            let mut hidden = HashSet::new();
            hidden.insert(HideKey::Var(0));
            let item = PinnedItem {
                thread_name: "main".to_string(),
                frame_label: "Foo.bar()".to_string(),
                item_label: "Foo.bar()".to_string(),
                snapshot: PinnedSnapshot::Frame {
                    variables: vec![
                        VariableInfo {
                            index: 0,
                            value: VariableValue::Null,
                        },
                        VariableInfo {
                            index: 1,
                            value: VariableValue::Null,
                        },
                    ],
                    object_fields: HashMap::new(),
                    object_static_fields: HashMap::new(),
                    collection_chunks: HashMap::new(),
                    truncated: false,
                },
                local_collapsed: HashSet::new(),
                hidden_fields: hidden,
                show_hidden,
                key: a_key(),
            };
            assert_matches_legacy(&item);
        }
    }

    /// Static fields present on the pinned object: both sides must treat the
    /// `[static fields]` section as a no-op (snapshots never render it).
    #[test]
    fn static_section_present_is_a_no_op_on_both_sides() {
        let mut object_fields = HashMap::new();
        object_fields.insert(10u64, vec![int_field("x", 1)]);
        let mut object_static_fields = HashMap::new();
        object_static_fields.insert(10u64, vec![int_field("STATIC_A", 9)]);
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Subtree {
                root_id: 10,
                object_fields,
                object_static_fields,
                collection_chunks: HashMap::new(),
                truncated: false,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
    }

    #[test]
    fn chunk_pagination_matches_legacy() {
        let entry = |index: usize| EntryInfo {
            index,
            key: None,
            value: FieldValue::Int(index as i32),
        };
        let page = |index: usize, offset: usize| CollectionPage {
            entries: vec![entry(index)],
            total_count: 250,
            offset,
            has_more: true,
        };
        let mut chunk_pages = HashMap::new();
        chunk_pages.insert(100usize, ChunkState::Loaded(page(100, 100)));
        // offset 200 intentionally absent: an unloaded chunk section, which
        // Snapshot mode omits entirely (`WalkCtx::omit_unloaded_chunks`).
        let mut chunks = HashMap::new();
        chunks.insert(
            0xAAu64,
            CollectionChunks {
                total_count: 250,
                eager_page: Some(page(0, 0)),
                chunk_pages,
            },
        );
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Subtree {
                root_id: 0xAA,
                object_fields: HashMap::new(),
                object_static_fields: HashMap::new(),
                collection_chunks: chunks,
                truncated: false,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
    }

    #[test]
    fn cyclic_matches_legacy() {
        let mut object_fields = HashMap::new();
        object_fields.insert(1u64, vec![ref_field("b", 2)]);
        object_fields.insert(2u64, vec![ref_field("a", 1)]);
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Frame {
                variables: vec![VariableInfo {
                    index: 0,
                    value: VariableValue::ObjectRef {
                        id: 1,
                        class_name: "A".to_string(),
                        entry_count: None,
                    },
                }],
                object_fields,
                object_static_fields: HashMap::new(),
                collection_chunks: HashMap::new(),
                truncated: false,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
        // Same row count invariant the legacy fixture pins down (see
        // `favorites_panel::tests::row_metadata_tests::
        // collect_row_metadata_cyclic_object_emits_one_row_not_infinite`).
        let (row_count, ..) = collect_row_metadata(&item);
        assert_eq!(row_count, 5);
    }

    #[test]
    fn zero_field_object_matches_legacy() {
        let mut object_fields = HashMap::new();
        object_fields.insert(10u64, vec![]);
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Subtree {
                root_id: 10,
                object_fields,
                object_static_fields: HashMap::new(),
                collection_chunks: HashMap::new(),
                truncated: false,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
    }

    #[test]
    fn frame_with_nested_objects_matches_legacy() {
        let mut object_fields = HashMap::new();
        object_fields.insert(10u64, vec![ref_field("child", 11)]);
        object_fields.insert(11u64, vec![int_field("value", 1)]);
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "Foo.bar()".to_string(),
            snapshot: PinnedSnapshot::Frame {
                variables: vec![VariableInfo {
                    index: 0,
                    value: VariableValue::ObjectRef {
                        id: 10,
                        class_name: "Node".to_string(),
                        entry_count: None,
                    },
                }],
                object_fields,
                object_static_fields: HashMap::new(),
                collection_chunks: HashMap::new(),
                truncated: false,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
    }

    /// `truncated = true` exercises the `start_count` prefix path (header +
    /// truncated-warning row before the walked body).
    #[test]
    fn truncated_frame_matches_legacy() {
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "Foo.bar()".to_string(),
            snapshot: PinnedSnapshot::Frame {
                variables: vec![
                    VariableInfo {
                        index: 0,
                        value: VariableValue::Null,
                    },
                    VariableInfo {
                        index: 1,
                        value: VariableValue::Null,
                    },
                ],
                object_fields: HashMap::new(),
                object_static_fields: HashMap::new(),
                collection_chunks: HashMap::new(),
                truncated: true,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
    }

    #[test]
    fn unavailable_object_ref_matches_legacy() {
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "Foo.bar()".to_string(),
            snapshot: PinnedSnapshot::Frame {
                variables: vec![VariableInfo {
                    index: 0,
                    value: VariableValue::ObjectRef {
                        id: 999,
                        class_name: "Node".to_string(),
                        entry_count: None,
                    },
                }],
                object_fields: HashMap::new(),
                object_static_fields: HashMap::new(),
                collection_chunks: HashMap::new(),
                truncated: false,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
    }

    #[test]
    fn primitive_and_unexpanded_ref_match_legacy() {
        let primitive = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Primitive {
                value_label: "42".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&primitive);

        let unexpanded = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::UnexpandedRef {
                class_name: "Foo".to_string(),
                object_id: 1,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&unexpanded);
    }

    /// Local collapse state: a collapsed root leaves `kind_map` marking the
    /// row collapsed and suppresses its children — proves `node.phase`
    /// (baked from `local_collapsed` by `walk_tree`) drives `kind_map`'s
    /// `is_collapsed` flag identically to the legacy `phase_for_path`.
    #[test]
    fn local_collapsed_matches_legacy() {
        let mut object_fields = HashMap::new();
        object_fields.insert(10u64, vec![int_field("x", 1), ref_field("child", 20)]);
        object_fields.insert(20u64, vec![int_field("y", 2)]);
        let path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        let mut collapsed = HashSet::new();
        collapsed.insert(path);
        let item = PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Subtree {
                root_id: 10,
                object_fields,
                object_static_fields: HashMap::new(),
                collection_chunks: HashMap::new(),
                truncated: false,
            },
            local_collapsed: collapsed,
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: a_key(),
        };
        assert_matches_legacy(&item);
    }
}
