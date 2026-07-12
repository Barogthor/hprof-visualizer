//! [`CursorNodeInfo`] — per-row resolved node data collected alongside the
//! cursor list from the single memoized walk.
//!
//! [`FlatCollector`] drives both the [`CursorCollector`] (producing the
//! `Vec<RenderCursor>` that `flat_items` returns) and a parallel
//! `Vec<CursorNodeInfo>` in ONE traversal, so the two vectors are the same
//! length and index-aligned. Task 5.2 indexes the info vector to resolve the
//! `selected_*` queries in O(1) instead of re-walking per query.

use hprof_engine::{FieldValue, VariableValue};

use crate::views::stack_view::{NavigationPath, RenderCursor};

use super::{CursorCollector, NodeKind, TreeNode, TreeVisitor};

/// Payload-free discriminant of a visited row's kind, aligned 1:1 with
/// `flat_items`. Consumed by Task 5.2's O(1) selection resolution; retained
/// with `dead_code` until that reader lands (mirrors [`NodeKind`]'s own
/// forward-consumer allowance).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CursorNodeKind {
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

/// One resolved row: its [`CursorNodeKind`] plus the `object_id`, collection
/// `entry_count`, and `path` the selection-resolution logic (Task 5.2) needs.
/// Built index-aligned with `flat_items()` from the same walk. Fields are read
/// by Task 5.2; `dead_code` is allowed until then.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct CursorNodeInfo {
    /// Kind discriminant of the row.
    pub kind: CursorNodeKind,
    /// Object id carried by the node, if any (mirrors `TreeNode::object_id`).
    pub object_id: Option<u64>,
    /// Collection entry count when the row's value is a collection `ObjectRef`.
    pub entry_count: Option<u64>,
    /// Semantic identity of the row (same as the aligned `RenderCursor`'s path).
    pub path: NavigationPath,
}

impl CursorNodeInfo {
    /// The sentinel info for the empty-stack `RenderCursor::NoFrames` row, which
    /// carries no real path.
    pub(crate) fn no_frames() -> Self {
        Self {
            kind: CursorNodeKind::NoFrames,
            object_id: None,
            entry_count: None,
            path: NavigationPath::from_segments(Vec::new()),
        }
    }
}

/// The collection `entry_count` of a field/entry value, if it is a collection
/// `ObjectRef`.
fn field_entry_count(value: &FieldValue) -> Option<u64> {
    match value {
        FieldValue::ObjectRef { entry_count, .. } => *entry_count,
        _ => None,
    }
}

/// The collection `entry_count` of a variable value, if it is a collection
/// `ObjectRef`.
fn var_entry_count(value: &VariableValue) -> Option<u64> {
    match value {
        VariableValue::ObjectRef { entry_count, .. } => *entry_count,
        VariableValue::Null => None,
    }
}

/// Resolves a [`TreeNode`] to its [`CursorNodeInfo`].
fn info_of(node: &TreeNode<'_>) -> CursorNodeInfo {
    let (kind, entry_count) = match &node.kind {
        NodeKind::Frame { .. } => (CursorNodeKind::Frame, None),
        NodeKind::Var(var, _) => (CursorNodeKind::Var, var_entry_count(&var.value)),
        NodeKind::Field(field, _, _) => (CursorNodeKind::Field, field_entry_count(&field.value)),
        NodeKind::StaticHeader => (CursorNodeKind::StaticHeader, None),
        NodeKind::Static(field, _) => (CursorNodeKind::Static, field_entry_count(&field.value)),
        NodeKind::Entry(entry) => (CursorNodeKind::Entry, field_entry_count(&entry.value)),
        NodeKind::ChunkHeader { .. } => (CursorNodeKind::ChunkHeader, None),
        NodeKind::NoFields => (CursorNodeKind::NoFields, None),
        NodeKind::Cyclic { field, .. } => (CursorNodeKind::Cyclic, field_entry_count(&field.value)),
        NodeKind::Loading => (CursorNodeKind::Loading, None),
        NodeKind::Overflow { .. } => (CursorNodeKind::Overflow, None),
        NodeKind::NoLocals => (CursorNodeKind::NoLocals, None),
        NodeKind::NoFrames => (CursorNodeKind::NoFrames, None),
    };
    CursorNodeInfo {
        kind,
        object_id: node.object_id,
        entry_count,
        path: node.path.clone(),
    }
}

/// Drives the [`CursorCollector`] and the aligned [`CursorNodeInfo`] vector
/// from a single [`walk_tree`](super::walk_tree) pass. The two outputs are the
/// same length and index-aligned by construction.
pub(crate) struct FlatCollector {
    cursors: CursorCollector,
    infos: Vec<CursorNodeInfo>,
}

impl FlatCollector {
    /// Creates an empty dual collector.
    pub(crate) fn new() -> Self {
        Self {
            cursors: CursorCollector::new(),
            infos: Vec::new(),
        }
    }

    /// Consumes the collector, returning the aligned `(cursors, infos)` pair.
    pub(crate) fn into_parts(self) -> (Vec<RenderCursor>, Vec<CursorNodeInfo>) {
        (self.cursors.into_items(), self.infos)
    }
}

impl TreeVisitor for FlatCollector {
    fn visit(&mut self, node: &TreeNode<'_>) {
        self.cursors.visit(node);
        self.infos.push(info_of(node));
    }
}
