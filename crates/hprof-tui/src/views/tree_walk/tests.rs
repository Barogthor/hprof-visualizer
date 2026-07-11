//! Tests for the `tree_walk` module.
//!
//! `visitor_receives_constructed_node` is the original scaffold compile-proof
//! that `TreeNode` / `NodeKind` / `TreeVisitor` wire together.
//!
//! The `walk_*` tests are the Task 2.2 oracle: a [`RecordingVisitor`] captures,
//! per visited node, its kind tag and cloned [`NavigationPath`]. Each
//! adversarial [`StackState`] fixture is walked and cross-checked against
//! `state.flat_items()`:
//!
//! - node COUNT must equal `flat_items().len()`, and
//! - the per-node PATH SEQUENCE must equal the path projected from each
//!   `RenderCursor` of `flat_items()`.
//!
//! Path-sequence equality (not a bare count) is what pins ordering plus the
//! placement of inert / cyclic nodes. Two fixtures additionally assert the
//! unified cyclic node's navigability flag (rule 3): a self-ref under a plain
//! object is `Cyclic { navigable: false }` (cursor `CyclicNode`), a self-ref
//! under a collection-entry object is `Cyclic { navigable: true }` (cursor
//! `At`) — one node kind, one payload flag, in both cases.

use super::*;
use crate::views::stack_view::{
    CollectionId, EntryIdx, FieldIdx, FrameId, NavigationPathBuilder, RenderCursor, StackState,
    StaticFieldIdx, VarIdx,
};
use hprof_engine::{CollectionPage, FieldValue, FrameInfo, LineNumber, VariableValue};

/// Trivial visitor counting how many nodes it has seen.
struct CountingVisitor {
    visits: usize,
}

impl TreeVisitor for CountingVisitor {
    fn visit(&mut self, _node: &TreeNode<'_>) {
        self.visits += 1;
    }
}

#[test]
fn visitor_receives_constructed_node() {
    let path = NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build();
    let node = TreeNode {
        path,
        depth: 1,
        kind: NodeKind::NoFields,
        phase: ExpansionPhase::Expanded,
        object_id: Some(42),
        hidden: false,
    };

    let mut visitor = CountingVisitor { visits: 0 };
    visitor.visit(&node);

    assert_eq!(visitor.visits, 1);
}

// === Recording visitor (Task 2.2 oracle) ===

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
enum KindTag {
    Frame,
    Var,
    Field,
    StaticHeader,
    Static,
    Entry,
    ChunkHeader,
    NoFields,
    Cyclic,
    Loading,
    Overflow,
    NoLocals,
    NoFrames,
}

fn tag_of(kind: &NodeKind<'_>) -> KindTag {
    match kind {
        NodeKind::Frame { .. } => KindTag::Frame,
        NodeKind::Var(..) => KindTag::Var,
        NodeKind::Field(..) => KindTag::Field,
        NodeKind::StaticHeader => KindTag::StaticHeader,
        NodeKind::Static(..) => KindTag::Static,
        NodeKind::Entry(..) => KindTag::Entry,
        NodeKind::ChunkHeader { .. } => KindTag::ChunkHeader,
        NodeKind::NoFields => KindTag::NoFields,
        NodeKind::Cyclic { .. } => KindTag::Cyclic,
        NodeKind::Loading => KindTag::Loading,
        NodeKind::Overflow { .. } => KindTag::Overflow,
        NodeKind::NoLocals => KindTag::NoLocals,
        NodeKind::NoFrames => KindTag::NoFrames,
    }
}

struct Recorded {
    kind: KindTag,
    path: NavigationPath,
    /// `Some(navigable)` for a `Cyclic` node, `None` for every other kind.
    cyclic_navigable: Option<bool>,
}

#[derive(Default)]
struct RecordingVisitor {
    nodes: Vec<Recorded>,
}

impl TreeVisitor for RecordingVisitor {
    fn visit(&mut self, node: &TreeNode<'_>) {
        let cyclic_navigable = match &node.kind {
            NodeKind::Cyclic { navigable, .. } => Some(*navigable),
            _ => None,
        };
        self.nodes.push(Recorded {
            kind: tag_of(&node.kind),
            path: node.path.clone(),
            cyclic_navigable,
        });
    }
}

fn path_of_cursor(cursor: &RenderCursor) -> Option<NavigationPath> {
    match cursor {
        RenderCursor::NoFrames => None,
        RenderCursor::At(p)
        | RenderCursor::LoadingNode(p)
        | RenderCursor::FailedNode(p)
        | RenderCursor::CyclicNode(p)
        | RenderCursor::SectionHeader(p)
        | RenderCursor::OverflowRow(p)
        | RenderCursor::InfoRow(p) => Some(p.clone()),
        RenderCursor::ChunkSection(p, _) => Some(p.clone()),
    }
}

// === Driver ===

/// Runs `walk_tree` over a single-frame fixture and returns the recorded
/// nodes. Collapsed frames carry no subtree, so `walk_tree` is not called for
/// them; the outer consumer emits their bare `Frame` row — mirrored here.
fn record_walk(
    state: &StackState,
    vars: &[VariableInfo],
    frame_id: u64,
    expanded: bool,
) -> RecordingVisitor {
    let object_phases = state.expansion.derive_object_phases();
    let data = TreeData {
        object_fields: &state.expansion.object_fields,
        object_static_fields: &state.expansion.object_static_fields,
        collection_chunks: &state.expansion.collection_chunks,
        object_errors: &state.expansion.object_errors,
        object_phases: &object_phases,
    };
    let mode = WalkMode::Live {
        expansion_phases: &state.expansion.expansion_phases,
        static_section_expanded: &state.expansion.static_section_expanded,
    };
    let mut rec = RecordingVisitor::default();
    if expanded {
        walk_tree(TreeRoot::Frame { vars, frame_id }, &data, mode, &mut rec);
    } else {
        let node = TreeNode {
            path: NavigationPathBuilder::frame_only(FrameId(frame_id)),
            depth: 1,
            kind: NodeKind::Frame {
                frame_id,
                expanded: false,
            },
            phase: ExpansionPhase::Collapsed,
            object_id: None,
            hidden: false,
        };
        rec.visit(&node);
    }
    rec
}

/// Asserts count + path-sequence equality against `flat_items`.
fn assert_aligned(state: &StackState, vars: &[VariableInfo], frame_id: u64, expanded: bool) {
    let rec = record_walk(state, vars, frame_id, expanded);
    let flat = state.flat_items();
    let walk_paths: Vec<NavigationPath> = rec.nodes.iter().map(|n| n.path.clone()).collect();
    let flat_paths: Vec<NavigationPath> = flat.iter().filter_map(path_of_cursor).collect();
    assert_eq!(
        rec.nodes.len(),
        flat.len(),
        "node count mismatch: walk={} flat={}",
        rec.nodes.len(),
        flat.len()
    );
    assert_eq!(walk_paths, flat_paths, "path sequence mismatch");
}

// === Fixture helpers ===

fn make_frame(frame_id: u64) -> FrameInfo {
    FrameInfo {
        frame_id,
        method_name: format!("method{frame_id}"),
        class_name: format!("Class{frame_id}"),
        source_file: format!("Class{frame_id}.java"),
        line: LineNumber::Line(1),
        has_variables: false,
    }
}

fn make_var_object_ref(index: usize, object_id: u64) -> VariableInfo {
    VariableInfo {
        index,
        value: VariableValue::ObjectRef {
            id: object_id,
            class_name: "Object".to_string(),
            entry_count: None,
        },
    }
}

fn make_coll_var(index: usize, object_id: u64, count: u64) -> VariableInfo {
    VariableInfo {
        index,
        value: VariableValue::ObjectRef {
            id: object_id,
            class_name: "java.util.ArrayList".to_string(),
            entry_count: Some(count),
        },
    }
}

fn obj_field(name: &str, id: u64) -> FieldInfo {
    FieldInfo {
        name: name.to_string(),
        value: FieldValue::ObjectRef {
            id,
            class_name: "Node".to_string(),
            entry_count: None,
            inline_value: None,
        },
    }
}

fn path_field(frame_id: u64, var_idx: usize, field_path: &[usize]) -> NavigationPath {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    b.build()
}

fn one_entry_collection(next_id: u64, is_collection: bool) -> CollectionChunks {
    CollectionChunks {
        total_count: 1,
        eager_page: Some(CollectionPage {
            entries: vec![hprof_engine::EntryInfo {
                index: 0,
                key: None,
                value: FieldValue::ObjectRef {
                    id: next_id,
                    class_name: "java.util.ArrayList".to_string(),
                    entry_count: if is_collection { Some(1) } else { None },
                    inline_value: None,
                },
            }],
            total_count: 1,
            offset: 0,
            has_more: false,
        }),
        chunk_pages: std::collections::HashMap::new(),
    }
}

// === Fixtures (adversarial shapes) ===

fn st_collapsed() -> (StackState, Vec<VariableInfo>, u64, bool) {
    (StackState::new(vec![make_frame(1)]), vec![], 1, false)
}

fn st_no_locals() -> (StackState, Vec<VariableInfo>, u64, bool) {
    let mut state = StackState::new(vec![make_frame(10)]);
    state.toggle_expand(10, vec![]);
    (state, vec![], 10, true)
}

fn st_zero_field() -> (StackState, Vec<VariableInfo>, u64, bool) {
    let vars = vec![make_var_object_ref(0, 99)];
    let mut state = StackState::new(vec![make_frame(10)]);
    state.toggle_expand(10, vars.clone());
    state.set_expansion_done_at_path(&path_field(10, 0, &[]), 99, vec![]);
    (state, vars, 10, true)
}

fn st_self_ref() -> (StackState, Vec<VariableInfo>, u64, bool) {
    let vars = vec![make_var_object_ref(0, 100)];
    let mut state = StackState::new(vec![make_frame(10)]);
    state.toggle_expand(10, vars.clone());
    state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, vec![obj_field("self", 100)]);
    (state, vars, 10, true)
}

fn st_indirect_cycle() -> (StackState, Vec<VariableInfo>, u64, bool) {
    let vars = vec![make_var_object_ref(0, 100)];
    let mut state = StackState::new(vec![make_frame(10)]);
    state.toggle_expand(10, vars.clone());
    state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, vec![obj_field("child", 200)]);
    state.set_expansion_done_at_path(
        &path_field(10, 0, &[0]),
        200,
        vec![obj_field("parent", 100)],
    );
    (state, vars, 10, true)
}

/// Distinct nested collections, no plain-object hop — only a path-length
/// guard stops this from outrunning `MAX_TREE_PATH_SEGMENTS` (18).
fn st_pure_nested_collections() -> (StackState, Vec<VariableInfo>, u64, bool) {
    let root_coll_id = 5000u64;
    let vars = vec![make_coll_var(0, root_coll_id, 1)];
    let mut state = StackState::new(vec![make_frame(10)]);
    state.toggle_expand(10, vars.clone());
    let var_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
    state
        .expansion
        .expansion_phases
        .insert(var_path.clone(), ExpansionPhase::Expanded);
    let rounds = 20;
    let mut coll_id = root_coll_id;
    let mut parent_path = var_path;
    for i in 0..rounds {
        let next_coll_id = root_coll_id + 1 + i as u64;
        state
            .expansion
            .collection_chunks
            .insert(coll_id, one_entry_collection(next_coll_id, true));
        let entry_path = NavigationPathBuilder::extend(parent_path.clone())
            .collection_entry(CollectionId(coll_id), EntryIdx(0))
            .build();
        state
            .expansion
            .expansion_phases
            .insert(entry_path.clone(), ExpansionPhase::Expanded);
        parent_path = entry_path;
        coll_id = next_coll_id;
    }
    (state, vars, 10, true)
}

fn st_static_overflow() -> (StackState, Vec<VariableInfo>, u64, bool) {
    let vars = vec![make_var_object_ref(0, 0xB00)];
    let mut state = StackState::new(vec![make_frame(10)]);
    state.toggle_expand(10, vars.clone());
    state.set_expansion_done_at_path(
        &path_field(10, 0, &[]),
        0xB00,
        vec![FieldInfo {
            name: "instance".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    let static_fields: Vec<FieldInfo> = (0..21)
        .map(|idx| FieldInfo {
            name: format!("STATIC_{idx}"),
            value: FieldValue::Int(idx),
        })
        .collect();
    state.set_static_fields(0xB00, static_fields);
    state
        .expansion
        .toggle_static_section(&path_field(10, 0, &[]));
    (state, vars, 10, true)
}

fn st_loading() -> (StackState, Vec<VariableInfo>, u64, bool) {
    let vars = vec![make_var_object_ref(0, 42)];
    let mut state = StackState::new(vec![make_frame(10)]);
    state.toggle_expand(10, vars.clone());
    state.set_expansion_loading(&path_field(10, 0, &[]));
    (state, vars, 10, true)
}

/// Static-object subtree: instance field + a `[static fields]` section whose
/// single static ref expands to a zero-field object (static empty → InfoRow).
fn st_zero_field_static() -> (StackState, Vec<VariableInfo>, u64, bool) {
    let vars = vec![make_var_object_ref(0, 0xA00)];
    let mut state = StackState::new(vec![make_frame(10)]);
    state.toggle_expand(10, vars.clone());
    state.set_expansion_done_at_path(
        &path_field(10, 0, &[]),
        0xA00,
        vec![FieldInfo {
            name: "instance".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.set_static_fields(
        0xA00,
        vec![FieldInfo {
            name: "S_CHILD".to_string(),
            value: FieldValue::ObjectRef {
                id: 0xB00,
                class_name: "Child".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }],
    );
    let static_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
        .static_field(StaticFieldIdx(0))
        .build();
    state.set_expansion_done_at_path(&static_path, 0xB00, vec![]);
    state
        .expansion
        .toggle_static_section(&path_field(10, 0, &[]));
    (state, vars, 10, true)
}

/// A collection whose single entry is an object with a self-referential
/// field: the cyclic ref is emitted as a NAVIGABLE `Field` (not `Cyclic`).
fn st_coll_entry_self_ref() -> (StackState, Vec<VariableInfo>, u64, bool) {
    let vars = vec![make_coll_var(0, 200, 1)];
    let mut state = StackState::new(vec![make_frame(10)]);
    state.toggle_expand(10, vars.clone());
    let var_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
    state
        .expansion
        .expansion_phases
        .insert(var_path.clone(), ExpansionPhase::Expanded);
    state
        .expansion
        .collection_chunks
        .insert(200, one_entry_collection(300, false));
    let entry_path = NavigationPathBuilder::extend(var_path)
        .collection_entry(CollectionId(200), EntryIdx(0))
        .build();
    state.set_expansion_done_at_path(&entry_path, 300, vec![obj_field("self", 300)]);
    (state, vars, 10, true)
}

/// A paginated collection (>100 entries) with one `ChunkState::Loaded` page.
/// Pins the chunk branch: the eager entry, a `ChunkHeader`, then the loaded
/// chunk's entry — the last shape on which `walk_tree` and the legacy `emit_*`
/// can be differentially diffed before `emit_*` is deleted.
fn st_chunk_pagination() -> (StackState, Vec<VariableInfo>, u64, bool) {
    let coll_id = 700u64;
    let vars = vec![make_coll_var(0, coll_id, 150)];
    let mut state = StackState::new(vec![make_frame(10)]);
    state.toggle_expand(10, vars.clone());
    let var_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
    state
        .expansion
        .expansion_phases
        .insert(var_path, ExpansionPhase::Expanded);
    let entry = |index: usize| hprof_engine::EntryInfo {
        index,
        key: None,
        value: FieldValue::ObjectRef {
            id: 800 + index as u64,
            class_name: "Node".to_string(),
            entry_count: None,
            inline_value: None,
        },
    };
    let page = |index: usize, offset: usize| CollectionPage {
        entries: vec![entry(index)],
        total_count: 150,
        offset,
        has_more: false,
    };
    let mut chunk_pages = std::collections::HashMap::new();
    chunk_pages.insert(100usize, ChunkState::Loaded(page(100, 100)));
    let cc = CollectionChunks {
        total_count: 150,
        eager_page: Some(page(0, 0)),
        chunk_pages,
    };
    state.expansion.collection_chunks.insert(coll_id, cc);
    (state, vars, 10, true)
}

// === Tests ===

#[test]
fn walk_matches_flat_chunk_pagination() {
    let (s, v, f, e) = st_chunk_pagination();
    assert_aligned(&s, &v, f, e);
}

#[test]
fn walk_matches_flat_collapsed() {
    let (s, v, f, e) = st_collapsed();
    assert_aligned(&s, &v, f, e);
}

#[test]
fn walk_matches_flat_no_locals() {
    let (s, v, f, e) = st_no_locals();
    assert_aligned(&s, &v, f, e);
}

#[test]
fn walk_matches_flat_zero_field() {
    let (s, v, f, e) = st_zero_field();
    assert_aligned(&s, &v, f, e);
}

#[test]
fn walk_matches_flat_self_ref() {
    let (s, v, f, e) = st_self_ref();
    assert_aligned(&s, &v, f, e);
}

#[test]
fn walk_matches_flat_indirect_cycle() {
    let (s, v, f, e) = st_indirect_cycle();
    assert_aligned(&s, &v, f, e);
}

#[test]
fn walk_matches_flat_pure_nested_collections() {
    let (s, v, f, e) = st_pure_nested_collections();
    assert_aligned(&s, &v, f, e);
}

#[test]
fn walk_matches_flat_static_overflow() {
    let (s, v, f, e) = st_static_overflow();
    assert_aligned(&s, &v, f, e);
}

#[test]
fn walk_matches_flat_loading() {
    let (s, v, f, e) = st_loading();
    assert_aligned(&s, &v, f, e);
}

#[test]
fn walk_matches_flat_zero_field_static() {
    let (s, v, f, e) = st_zero_field_static();
    assert_aligned(&s, &v, f, e);
}

#[test]
fn walk_matches_flat_coll_entry_self_ref() {
    let (s, v, f, e) = st_coll_entry_self_ref();
    assert_aligned(&s, &v, f, e);
}

/// Rule 3, context A: a self-ref under a PLAIN object is a non-navigable
/// `Cyclic` marker (cursor `CyclicNode`).
#[test]
fn plain_object_self_ref_emits_non_navigable_cyclic_node() {
    let (s, v, f, e) = st_self_ref();
    let rec = record_walk(&s, &v, f, e);
    let cyclic = rec
        .nodes
        .iter()
        .find(|n| n.kind == KindTag::Cyclic)
        .expect("plain-object self-ref must emit a Cyclic node");
    assert_eq!(
        cyclic.cyclic_navigable,
        Some(false),
        "plain-object cyclic must be non-navigable"
    );
}

/// `TreeRoot::Subtree` + `WalkMode::Snapshot`: the synthetic root is expanded
/// in place (no row of its own), its instance fields recursing like a frame
/// variable's would. `hidden × show_hidden` drives the overlay: a hidden field
/// is skipped when `!show_hidden` and emitted (still one node) when it is.
#[test]
fn walk_subtree_snapshot_expands_root_and_applies_hidden_overlay() {
    let mut object_fields = HashMap::new();
    object_fields.insert(
        10u64,
        vec![
            FieldInfo {
                name: "x".to_string(),
                value: FieldValue::Int(1),
            },
            obj_field("child", 20),
        ],
    );
    object_fields.insert(20u64, vec![obj_field("leaf", 30)]);
    object_fields.insert(30u64, vec![]);
    let static_fields = HashMap::new();
    let chunks = HashMap::new();
    let errors = HashMap::new();
    let phases = HashMap::new();
    let data = TreeData {
        object_fields: &object_fields,
        object_static_fields: &static_fields,
        collection_chunks: &chunks,
        object_errors: &errors,
        object_phases: &phases,
    };
    let collapsed = HashSet::new();

    let walk = |hidden: &HashSet<HideKey>, show_hidden: bool| {
        let mode = WalkMode::Snapshot {
            local_collapsed: &collapsed,
            hidden_fields: hidden,
            show_hidden,
        };
        let mut rec = RecordingVisitor::default();
        walk_tree(TreeRoot::Subtree { root_id: 10 }, &data, mode, &mut rec);
        rec.nodes.iter().map(|n| n.kind).collect::<Vec<_>>()
    };

    // Visible: x, child, child.leaf, leaf's (no fields) sentinel.
    assert_eq!(
        walk(&HashSet::new(), false),
        vec![
            KindTag::Field,
            KindTag::Field,
            KindTag::Field,
            KindTag::NoFields,
        ]
    );

    let mut hidden = HashSet::new();
    hidden.insert(HideKey::Field {
        parent_id: 10,
        field_idx: 0,
    });
    // Hidden `x` with !show_hidden → skipped entirely.
    assert_eq!(
        walk(&hidden, false),
        vec![KindTag::Field, KindTag::Field, KindTag::NoFields]
    );
    // Hidden `x` with show_hidden → placeholder Field node kept.
    assert_eq!(
        walk(&hidden, true),
        vec![
            KindTag::Field,
            KindTag::Field,
            KindTag::Field,
            KindTag::NoFields,
        ]
    );
}

/// Rule 3, context B: a self-ref under a COLLECTION-ENTRY object is a
/// NAVIGABLE `Cyclic` node (cursor `At`) — the same unified kind, flagged
/// navigable rather than a distinct `Field`.
#[test]
fn collection_entry_self_ref_emits_navigable_cyclic_node() {
    let (s, v, f, e) = st_coll_entry_self_ref();
    let rec = record_walk(&s, &v, f, e);
    let last = rec.nodes.last().expect("must emit nodes");
    assert_eq!(
        last.kind,
        KindTag::Cyclic,
        "the deepest node must be the unified Cyclic node"
    );
    assert_eq!(
        last.cyclic_navigable,
        Some(true),
        "collection-entry cyclic must be navigable"
    );
}
