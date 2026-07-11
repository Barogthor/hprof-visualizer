//! The single authoritative tree traversal shared by the cursor, render and
//! metadata consumers.

use std::collections::{HashMap, HashSet};

use hprof_engine::{EntryInfo, FieldInfo, VariableInfo};

use crate::app::cursor_command::ChunkKind;
use crate::favorites::HideKey;

use super::stack_view::{CollectionChunks, ExpansionPhase, NavigationPath};
use super::tree_render::TreeRoot;

/// Maximum `NavigationPath` segment depth a walk will descend before
/// truncating. The single depth home for the unified walker (TUI-19 fix).
// Unread until `walk_tree`'s body (Task 2.2) replaces the four hardcoded
// `18` guards. Remove this allow once that lands.
#[allow(dead_code)]
pub(crate) const MAX_TREE_PATH_SEGMENTS: usize = 18;

/// A single visited node. One node == one rendered line == one cursor ==
/// one metadata entry. All info the three consumers need is here.
// Fields are set but never read outside this scaffold's own test until the
// render/cursor/metadata consumers are wired in Task 2.3.
#[allow(dead_code)]
pub(crate) struct TreeNode<'a> {
    /// Semantic identity of the row. Owned (cloned per node) — a deliberate
    /// deviation from the spec's `&'a NavigationPath`. Matches today's
    /// `flat_items`, which already clones paths into its cursors; the
    /// borrow-optimized form is deferred to L6's render memoization (R7).
    pub path: NavigationPath,
    /// Derived from `path.segments().len()`, never passed as a parameter.
    pub depth: usize,
    pub kind: NodeKind<'a>,
    pub phase: ExpansionPhase,
    pub object_id: Option<u64>,
    /// Pre-resolved via `HideKey` in Snapshot mode; always false in Live mode.
    pub hidden: bool,
}

/// What a visited node IS. Inert variants (`NoFields`, `Cyclic`, `Loading`,
/// `Overflow`, `ChunkHeader`) MUST be emitted — that is the TUI-18 fix.
// Most variants are only constructed once `walk_tree`'s body (Task 2.2) and
// the consumer migrations (Task 2.3) land. Remove this allow once that lands.
#[allow(dead_code)]
pub(crate) enum NodeKind<'a> {
    Frame {
        frame_id: u64,
        expanded: bool,
    },
    Var(&'a VariableInfo, usize), // (var, var_idx)
    Field(&'a FieldInfo, usize),  // (field, field_idx)
    StaticHeader,                 // `[static fields]` header
    Static(&'a FieldInfo, usize), // (static field, static_idx)
    Entry(&'a EntryInfo),         // one collection entry
    ChunkHeader {
        offset: usize,
        limit: usize,
        state: ChunkKind,
    },
    NoFields, // `(no fields)` — inert
    Cyclic {
        object_id: u64,
    }, // cyclic ref marker
    Loading,  // spinner row
    Overflow {
        hidden: usize,
    }, // `[+N more static fields]`
    NoLocals, // `(no locals)` frame row
    NoFrames, // empty stack
}

/// Receives one callback per visited node, in traversal order.
// `visit` is only called from this scaffold's own test until `walk_tree`
// (Task 2.2) and its call sites (Task 2.3) land. Remove this allow then.
#[allow(dead_code)]
pub(crate) trait TreeVisitor {
    fn visit(&mut self, node: &TreeNode<'_>);
}

/// Immutable inputs to the walk. Borrowed from `ExpansionRegistry` (Live)
/// or a `PinnedSnapshot` (Snapshot).
// Never constructed until `walk_tree`'s call sites (Task 2.3) build it from
// `ExpansionRegistry` / `PinnedSnapshot`. Remove this allow once that lands.
#[allow(dead_code)]
pub(crate) struct TreeData<'a> {
    pub object_fields: &'a HashMap<u64, Vec<FieldInfo>>,
    pub object_static_fields: &'a HashMap<u64, Vec<FieldInfo>>,
    pub collection_chunks: &'a HashMap<u64, CollectionChunks>,
    pub object_errors: &'a HashMap<u64, String>,
}

/// Mode-specific policy. Live drives the stack view; Snapshot the favorites
/// panel (frozen: no live phases, has hidden/collapse).
// Never constructed until `walk_tree`'s call sites (Task 2.3) pass Live or
// Snapshot policy in. Remove this allow once that lands.
#[allow(dead_code)]
pub(crate) enum WalkMode<'a> {
    Live {
        expansion_phases: &'a HashMap<NavigationPath, ExpansionPhase>,
        static_section_expanded: &'a HashSet<NavigationPath>,
    },
    Snapshot {
        local_collapsed: &'a HashSet<NavigationPath>,
        hidden_fields: &'a HashSet<HideKey>,
        show_hidden: bool,
    },
}

/// THE traversal. Sole owner of ordering, cycles, depth, inert-node emission.
// Not called until Task 2.3 wires the cursor/render/metadata consumers onto
// it. The body itself lands in Task 2.2. Remove this allow once 2.3 lands.
#[allow(dead_code)]
pub(crate) fn walk_tree(
    _root: TreeRoot<'_>,
    _data: &TreeData<'_>,
    _mode: WalkMode<'_>,
    _v: &mut impl TreeVisitor,
) {
    todo!("implemented in Task 2.2")
}

#[cfg(test)]
mod tests;
