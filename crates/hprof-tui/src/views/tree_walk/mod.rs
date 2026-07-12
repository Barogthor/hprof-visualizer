//! The single authoritative tree traversal shared by the cursor, render and
//! metadata consumers.

use std::collections::{HashMap, HashSet};

use hprof_engine::{EntryInfo, FieldInfo, FieldValue, VariableInfo, VariableValue};

use crate::app::cursor_command::ChunkKind;
use crate::favorites::HideKey;

use super::stack_view::{
    ChunkState, CollectionChunks, CollectionId, EntryIdx, ExpansionPhase, FieldIdx, FrameId,
    NavigationPath, NavigationPathBuilder, STATIC_FIELDS_RENDER_LIMIT, StaticFieldIdx, VarIdx,
    compute_chunk_ranges,
};
use super::tree_render::TreeRoot;

/// Maximum `NavigationPath` segment depth a walk will descend before
/// truncating. The single depth home for the unified walker (TUI-19 fix).
pub(crate) const MAX_TREE_PATH_SEGMENTS: usize = 18;

/// A single visited node. One node == one rendered line == one cursor ==
/// one metadata entry. All info the three consumers need is here.
///
/// The cursor consumer ([`CursorCollector`]) reads only `path` + `kind`;
/// `depth`, `phase`, `object_id`, `hidden` are read by the render consumer
/// ([`ItemRenderer`](super::ItemRenderer)), now wired into
/// `render_variable_tree` (Task 3.2b), so every field has a production reader.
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
///
/// The cursor consumer matches by variant tag only; payload fields are read by
/// the render consumer ([`ItemRenderer`](super::ItemRenderer)) and the metadata
/// consumer ([`MetadataVisitor`](super::MetadataVisitor)) — the latter reads
/// `Field`'s `field_idx`/`parent_id` to rebuild `HideKey::Field`. `NoFrames` is
/// the sole variant the walker never constructs (the flat-list consumer pushes
/// [`RenderCursor::NoFrames`](super::super::stack_view::RenderCursor) directly
/// when a walk yields zero nodes) — hence its variant-level `dead_code` allow.
pub(crate) enum NodeKind<'a> {
    Frame {
        frame_id: u64,
        expanded: bool,
    },
    Var(&'a VariableInfo, usize), // (var, var_idx)
    /// `(field, field_idx, parent_id)`. `parent_id` — the id of the object
    /// this field belongs to — is carried only for the metadata consumer
    /// (Phase 4): it rebuilds the exact `HideKey::Field` the legacy
    /// `MetadataCollector` used, which the walker itself only ever held as a
    /// local (never emitted) before this enrichment (Task 4.1).
    Field(&'a FieldInfo, usize, u64),
    StaticHeader, // `[static fields]` header
    // `static_idx` is unread by every consumer (static fields have no
    // `HideKey`); kept for symmetry with `Var`/`Field` and future metadata use.
    Static(&'a FieldInfo, #[allow(dead_code)] usize),
    Entry(&'a EntryInfo), // one collection entry
    ChunkHeader {
        offset: usize,
        limit: usize,
        state: ChunkKind,
    },
    NoFields, // `(no fields)` — inert
    Cyclic {
        /// The referencing field: its name + `ObjectRef` class/id drive the
        /// exact `↻` marker text, so the render consumer never re-derives it.
        field: &'a FieldInfo,
        /// The object being expanded, for the `self-ref` (`== ref id`) vs
        /// `cyclic` label choice — mirrors `append_fields_expanded`.
        parent_object_id: u64,
        /// `true` only under a collection-entry object: the cursor maps it to
        /// [`RenderCursor::At`] (navigable). Plain/static refs are `false`
        /// (cursor [`RenderCursor::CyclicNode`]). The render is identical.
        navigable: bool,
    }, // cyclic ref marker
    Loading,  // spinner row
    Overflow {
        hidden: usize,
    }, // `[+N more static fields]`
    NoLocals, // `(no locals)` frame row
    /// Empty stack. Never constructed by the walker — the flat-list consumer
    /// emits the empty-stack row directly; kept for `NodeKind` completeness.
    #[allow(dead_code)]
    NoFrames,
}

/// Receives one callback per visited node, in traversal order.
pub(crate) trait TreeVisitor {
    fn visit(&mut self, node: &TreeNode<'_>);
}

/// Immutable inputs to the walk. Borrowed from `ExpansionRegistry` (Live)
/// or a `PinnedSnapshot` (Snapshot).
///
/// `object_errors` is read by the render consumer
/// ([`ItemRenderer`](super::ItemRenderer)) to surface failed expansions; the
/// cursor consumer never inspects it. `object_phases` is the object-id-keyed
/// phase map used both by [`WalkMode::Derived`]'s phase resolution and by the
/// render consumer's `unavailable` (`?`) predicate.
pub(crate) struct TreeData<'a> {
    pub object_fields: &'a HashMap<u64, Vec<FieldInfo>>,
    pub object_static_fields: &'a HashMap<u64, Vec<FieldInfo>>,
    pub collection_chunks: &'a HashMap<u64, CollectionChunks>,
    pub object_errors: &'a HashMap<u64, String>,
    pub object_phases: &'a HashMap<u64, ExpansionPhase>,
}

/// Mode-specific policy. Live drives the stack view; Snapshot the favorites
/// panel (frozen collapse state); Derived reproduces the legacy
/// object-id-keyed phase lookup that `render_variable_tree` used when neither
/// path-keyed phase source was supplied.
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
    /// Legacy `object_phases`-keyed regime: phase is looked up by object id in
    /// [`TreeData::object_phases`]. `snapshot_mode` mirrors the render option —
    /// it gates unloaded-chunk omission and forces loaded collections to
    /// `Expanded` when off (the old `object_ref_state` collection rule). The
    /// `[static fields]` section is always omitted (this regime never carried
    /// live section state).
    Derived {
        hidden_fields: &'a HashSet<HideKey>,
        show_hidden: bool,
        snapshot_mode: bool,
    },
}

/// THE traversal. Sole owner of ordering, cycles, depth, inert-node emission.
///
/// A faithful re-expression of `flat_items` + the nine `emit_*` cursor
/// functions in `stack_view::state`. Emits one [`TreeNode`] per rendered row
/// (including inert `NoFields` / `Loading` / `Overflow` / `ChunkHeader` /
/// `NoLocals` rows) in exactly `flat_items` order.
pub(crate) fn walk_tree(
    root: TreeRoot<'_>,
    data: &TreeData<'_>,
    mode: WalkMode<'_>,
    v: &mut impl TreeVisitor,
) {
    let ctx = WalkCtx { data, mode: &mode };
    match root {
        TreeRoot::Frame { vars, frame_id } => walk_frame(&ctx, vars, frame_id, v),
        TreeRoot::Subtree { root_id } => walk_subtree(&ctx, root_id, v),
    }
}

/// Immutable walk context bundling the data caches and the mode policy so the
/// per-kind helpers stay under the argument-count and line budgets.
struct WalkCtx<'a, 'b> {
    data: &'b TreeData<'a>,
    mode: &'b WalkMode<'a>,
}

impl WalkCtx<'_, '_> {
    /// Whether the `[static fields]` section is omitted entirely. Live shows
    /// it; both frozen regimes (Snapshot / Derived) drop it — neither carries
    /// live section state.
    fn omit_static_section(&self) -> bool {
        matches!(
            self.mode,
            WalkMode::Snapshot { .. } | WalkMode::Derived { .. }
        )
    }

    /// Whether unloaded chunk sections are omitted. Frozen snapshots cannot
    /// fetch new pages, so they hide them; Derived mirrors the render option.
    fn omit_unloaded_chunks(&self) -> bool {
        match self.mode {
            WalkMode::Live { .. } => false,
            WalkMode::Snapshot { .. } => true,
            WalkMode::Derived { snapshot_mode, .. } => *snapshot_mode,
        }
    }
}

/// Walks a favorites snapshot's synthetic root: its expanded fields (or, when
/// the root is a collection, its entries) at the depth-2 synthetic root path
/// (`FrameId(root_id) / VarIdx(0)`), the root itself never getting a row of its
/// own. Ports `render_variable_tree`'s `TreeRoot::Subtree` dispatch — the root
/// collection is walked unconditionally (no phase gate), exactly as the render
/// and metadata traversals do.
fn walk_subtree<'a>(ctx: &WalkCtx<'a, '_>, root_id: u64, v: &mut impl TreeVisitor) {
    let root_path = NavigationPathBuilder::new(FrameId(root_id), VarIdx(0)).build();
    if let Some(cc) = ctx.data.collection_chunks.get(&root_id) {
        let mut visited_collections = HashSet::new();
        walk_collection_inner(
            ctx,
            &root_path,
            CollectionId(root_id),
            cc,
            &mut visited_collections,
            v,
        );
    } else {
        let mut visited = HashSet::new();
        walk_object_children(ctx, root_id, root_path, &mut visited, v);
    }
}

/// Selects the cyclic-marker and recursion target for a field list. The
/// divergence is load-bearing (contract rule 3): only `CollEntryObj` treats a
/// cyclic ref as a navigable `Field`; the other contexts emit `Cyclic`.
#[derive(Clone, Copy)]
enum FieldCtx {
    Plain,
    Static,
    CollEntryObj,
    CollEntryStatic,
}

/// Selects the static-object-children walker used for `[static fields]` refs.
#[derive(Clone, Copy)]
enum StaticCtx {
    Plain,
    CollEntry,
}

/// The single phase resolver (contract rule 5), replacing the three legacy
/// lookups. Live reads `expansion_phases[path]`; Snapshot maps
/// `local_collapsed` + data presence, with `Loading` unreachable.
fn resolve_phase(ctx: &WalkCtx, path: &NavigationPath, object_id: u64) -> ExpansionPhase {
    match ctx.mode {
        WalkMode::Live {
            expansion_phases, ..
        } => expansion_phases
            .get(path)
            .cloned()
            .unwrap_or(ExpansionPhase::Collapsed),
        WalkMode::Snapshot {
            local_collapsed, ..
        } => {
            if local_collapsed.contains(path) {
                return ExpansionPhase::Collapsed;
            }
            let has_data = ctx.data.object_fields.contains_key(&object_id)
                || ctx.data.object_static_fields.contains_key(&object_id)
                || ctx.data.collection_chunks.contains_key(&object_id);
            if has_data {
                ExpansionPhase::Expanded
            } else {
                ExpansionPhase::Collapsed
            }
        }
        WalkMode::Derived { snapshot_mode, .. } => {
            // Old `object_ref_state` rule: a loaded collection with the render
            // option off is forced open regardless of its object phase.
            if !*snapshot_mode && ctx.data.collection_chunks.contains_key(&object_id) {
                return ExpansionPhase::Expanded;
            }
            ctx.data
                .object_phases
                .get(&object_id)
                .cloned()
                .unwrap_or(ExpansionPhase::Collapsed)
        }
    }
}

/// Whether the `[static fields]` section at `path` is expanded. Snapshot mode
/// has no live section state, so it is always collapsed there.
fn static_expanded(ctx: &WalkCtx, path: &NavigationPath) -> bool {
    match ctx.mode {
        WalkMode::Live {
            static_section_expanded,
            ..
        } => static_section_expanded.contains(path),
        WalkMode::Snapshot { .. } | WalkMode::Derived { .. } => false,
    }
}

fn field_object_id(value: &FieldValue) -> Option<u64> {
    match value {
        FieldValue::ObjectRef { id, .. } => Some(*id),
        _ => None,
    }
}

/// Emits one node, deriving `depth` from the node's own path.
fn emit(
    v: &mut impl TreeVisitor,
    path: NavigationPath,
    kind: NodeKind<'_>,
    phase: ExpansionPhase,
    object_id: Option<u64>,
) {
    let depth = path.segments().len();
    let node = TreeNode {
        path,
        depth,
        kind,
        phase,
        object_id,
        hidden: false,
    };
    v.visit(&node);
}

/// The snapshot hidden-overlay decision for one field or variable. The live
/// view never hides, so this is always [`HiddenState::Visible`] there.
enum HiddenState {
    /// Render the row normally.
    Visible,
    /// Emit a `▪ [hidden: …]` placeholder and do not recurse (`show_hidden`).
    Placeholder,
    /// Emit nothing at all (`!show_hidden`).
    Skip,
}

/// Resolves the hidden overlay for `key`. Live mode is always
/// [`HiddenState::Visible`]; Snapshot mode mirrors `hidden_field_skip` /
/// `append_fields_expanded`'s hidden handling exactly.
fn hidden_state(ctx: &WalkCtx, key: HideKey) -> HiddenState {
    let (hidden_fields, show_hidden) = match ctx.mode {
        WalkMode::Live { .. } => return HiddenState::Visible,
        WalkMode::Snapshot {
            hidden_fields,
            show_hidden,
            ..
        }
        | WalkMode::Derived {
            hidden_fields,
            show_hidden,
            ..
        } => (hidden_fields, show_hidden),
    };
    if !hidden_fields.contains(&key) {
        HiddenState::Visible
    } else if *show_hidden {
        HiddenState::Placeholder
    } else {
        HiddenState::Skip
    }
}

/// Emits a hidden placeholder node (`node.hidden = true`); the render consumer
/// draws the `▪ [hidden: …]` row and never recurses into it.
fn emit_hidden(v: &mut impl TreeVisitor, path: NavigationPath, kind: NodeKind<'_>) {
    let depth = path.segments().len();
    v.visit(&TreeNode {
        path,
        depth,
        kind,
        phase: ExpansionPhase::Collapsed,
        object_id: None,
        hidden: true,
    });
}

/// Walks one expanded frame: the `Frame` row, then per-variable rows and
/// subtrees (or the inert `NoLocals` row when the frame has no variables).
fn walk_frame<'a>(
    ctx: &WalkCtx<'a, '_>,
    vars: &'a [VariableInfo],
    frame_id: u64,
    v: &mut impl TreeVisitor,
) {
    let frame_path = NavigationPathBuilder::frame_only(FrameId(frame_id));
    let frame_node = NodeKind::Frame {
        frame_id,
        expanded: true,
    };
    emit(v, frame_path, frame_node, ExpansionPhase::Expanded, None);
    if vars.is_empty() {
        let var_path = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(0)).build();
        emit(
            v,
            var_path,
            NodeKind::NoLocals,
            ExpansionPhase::Collapsed,
            None,
        );
        return;
    }
    for (vi, var) in vars.iter().enumerate() {
        let var_path = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(vi)).build();
        match hidden_state(ctx, HideKey::Var(vi)) {
            HiddenState::Skip => continue,
            HiddenState::Placeholder => {
                emit_hidden(v, var_path, NodeKind::Var(var, vi));
                continue;
            }
            HiddenState::Visible => {}
        }
        let obj_id = match &var.value {
            VariableValue::ObjectRef { id, .. } => Some(*id),
            VariableValue::Null => None,
        };
        let phase = resolve_phase(ctx, &var_path, obj_id.unwrap_or(0));
        emit(v, var_path.clone(), NodeKind::Var(var, vi), phase, obj_id);
        match &var.value {
            VariableValue::ObjectRef {
                id,
                entry_count: Some(_),
                ..
            } => walk_collection(ctx, &var_path, CollectionId(*id), v),
            VariableValue::ObjectRef { id, .. } => {
                let mut visited = HashSet::new();
                walk_object_children(ctx, *id, var_path, &mut visited, v);
            }
            VariableValue::Null => {}
        }
    }
}

/// Ports `emit_object_children`: an expanded plain object's fields (index
/// order), then its `[static fields]` section.
fn walk_object_children<'a>(
    ctx: &WalkCtx<'a, '_>,
    object_id: u64,
    parent_path: NavigationPath,
    visited: &mut HashSet<u64>,
    v: &mut impl TreeVisitor,
) {
    if parent_path.segments().len() >= MAX_TREE_PATH_SEGMENTS {
        return;
    }
    match resolve_phase(ctx, &parent_path, object_id) {
        ExpansionPhase::Collapsed | ExpansionPhase::Failed => {}
        ExpansionPhase::Loading => {
            emit(
                v,
                parent_path,
                NodeKind::Loading,
                ExpansionPhase::Loading,
                Some(object_id),
            );
        }
        ExpansionPhase::Expanded => {
            visited.insert(object_id);
            let fields = ctx.data.object_fields.get(&object_id);
            if fields.map(|f| f.len()).unwrap_or(0) == 0 {
                let no_fields = NavigationPathBuilder::extend(parent_path.clone())
                    .field(FieldIdx(0))
                    .build();
                emit(
                    v,
                    no_fields,
                    NodeKind::NoFields,
                    ExpansionPhase::Expanded,
                    None,
                );
            } else {
                walk_fields(
                    ctx,
                    &parent_path,
                    object_id,
                    fields.unwrap(),
                    visited,
                    v,
                    FieldCtx::Plain,
                );
            }
            walk_static_rows(ctx, &parent_path, object_id, v, StaticCtx::Plain);
            visited.remove(&object_id);
        }
    }
}

/// Builds a field's child path from its parent and 0-based index.
fn field_child_path(parent_path: &NavigationPath, idx: usize) -> NavigationPath {
    NavigationPathBuilder::extend(parent_path.clone())
        .field(FieldIdx(idx))
        .build()
}

/// Shared field-list iteration. Applies the snapshot hidden overlay, then the
/// unified cyclic node vs recursion (contract rule 3). `parent_object_id` is
/// the object being expanded, needed for both the hide key and the cyclic
/// `self-ref` label.
fn walk_fields<'a>(
    ctx: &WalkCtx<'a, '_>,
    parent_path: &NavigationPath,
    parent_object_id: u64,
    fields: &'a [FieldInfo],
    visited: &mut HashSet<u64>,
    v: &mut impl TreeVisitor,
    fctx: FieldCtx,
) {
    for (idx, field) in fields.iter().enumerate() {
        let key = HideKey::Field {
            parent_id: parent_object_id,
            field_idx: idx,
        };
        match hidden_state(ctx, key) {
            HiddenState::Skip => continue,
            HiddenState::Placeholder => {
                emit_hidden(
                    v,
                    field_child_path(parent_path, idx),
                    NodeKind::Field(field, idx, parent_object_id),
                );
                continue;
            }
            HiddenState::Visible => {}
        }
        walk_visible_field(
            ctx,
            parent_object_id,
            field_child_path(parent_path, idx),
            field,
            idx,
            visited,
            v,
            fctx,
        );
    }
}

/// Emits one visible field: a unified [`NodeKind::Cyclic`] when its ref is an
/// open ancestor (no recursion), else the [`NodeKind::Field`] row and its
/// per-context descent.
#[allow(clippy::too_many_arguments)]
fn walk_visible_field<'a>(
    ctx: &WalkCtx<'a, '_>,
    parent_object_id: u64,
    child_path: NavigationPath,
    field: &'a FieldInfo,
    idx: usize,
    visited: &mut HashSet<u64>,
    v: &mut impl TreeVisitor,
    fctx: FieldCtx,
) {
    let child_id = field_object_id(&field.value);
    if let Some(id) = child_id.filter(|id| visited.contains(id)) {
        let phase = resolve_phase(ctx, &child_path, id);
        let cyclic = NodeKind::Cyclic {
            field,
            parent_object_id,
            navigable: matches!(fctx, FieldCtx::CollEntryObj),
        };
        emit(v, child_path, cyclic, phase, child_id);
        return;
    }
    let phase = resolve_phase(ctx, &child_path, child_id.unwrap_or(0));
    emit(
        v,
        child_path.clone(),
        NodeKind::Field(field, idx, parent_object_id),
        phase,
        child_id,
    );
    match &field.value {
        FieldValue::ObjectRef {
            id,
            entry_count: Some(_),
            ..
        } => walk_collection(ctx, &child_path, CollectionId(*id), v),
        FieldValue::ObjectRef { id, .. } => descend_field(ctx, *id, child_path, visited, v, fctx),
        _ => {}
    }
}

/// Recurses into a non-collection object-ref field per its `FieldCtx`.
fn descend_field<'a>(
    ctx: &WalkCtx<'a, '_>,
    id: u64,
    child_path: NavigationPath,
    visited: &mut HashSet<u64>,
    v: &mut impl TreeVisitor,
    fctx: FieldCtx,
) {
    match fctx {
        FieldCtx::Plain => walk_object_children(ctx, id, child_path, visited, v),
        FieldCtx::Static => walk_static_object_children(ctx, child_path, id, visited, v),
        FieldCtx::CollEntryObj => {
            walk_collection_entry_obj_children(ctx, &child_path, id, visited, v)
        }
        FieldCtx::CollEntryStatic => {
            walk_coll_entry_static_object_children(ctx, child_path, id, visited, v)
        }
    }
}

/// Ports `emit_static_object_children`: a static ref's expanded object
/// (empty → inert `NoFields`, missing data → `Loading`). No static section.
fn walk_static_object_children<'a>(
    ctx: &WalkCtx<'a, '_>,
    static_path: NavigationPath,
    obj_id: u64,
    visited: &mut HashSet<u64>,
    v: &mut impl TreeVisitor,
) {
    if static_path.segments().len() >= MAX_TREE_PATH_SEGMENTS {
        return;
    }
    match resolve_phase(ctx, &static_path, obj_id) {
        ExpansionPhase::Collapsed | ExpansionPhase::Failed => {}
        ExpansionPhase::Loading => {
            emit(
                v,
                static_path,
                NodeKind::Loading,
                ExpansionPhase::Loading,
                Some(obj_id),
            );
        }
        ExpansionPhase::Expanded => match ctx.data.object_fields.get(&obj_id) {
            None => emit(
                v,
                static_path,
                NodeKind::Loading,
                ExpansionPhase::Loading,
                Some(obj_id),
            ),
            Some(fields) if fields.is_empty() => {
                let no_fields = NavigationPathBuilder::extend(static_path)
                    .field(FieldIdx(0))
                    .build();
                emit(
                    v,
                    no_fields,
                    NodeKind::NoFields,
                    ExpansionPhase::Expanded,
                    None,
                );
            }
            Some(fields) => {
                visited.insert(obj_id);
                walk_fields(
                    ctx,
                    &static_path,
                    obj_id,
                    fields,
                    visited,
                    v,
                    FieldCtx::Static,
                );
                visited.remove(&obj_id);
            }
        },
    }
}

/// Ports `emit_collection_entry_obj_children`: an entry object's fields (with
/// the navigable-cycle nuance), then its `[static fields]` section.
fn walk_collection_entry_obj_children<'a>(
    ctx: &WalkCtx<'a, '_>,
    entry_path: &NavigationPath,
    obj_id: u64,
    visited: &mut HashSet<u64>,
    v: &mut impl TreeVisitor,
) {
    if entry_path.segments().len() >= MAX_TREE_PATH_SEGMENTS {
        return;
    }
    match resolve_phase(ctx, entry_path, obj_id) {
        ExpansionPhase::Collapsed | ExpansionPhase::Failed => {}
        ExpansionPhase::Loading => {
            emit(
                v,
                entry_path.clone(),
                NodeKind::Loading,
                ExpansionPhase::Loading,
                Some(obj_id),
            );
        }
        ExpansionPhase::Expanded => {
            match ctx.data.object_fields.get(&obj_id) {
                None => emit(
                    v,
                    entry_path.clone(),
                    NodeKind::Loading,
                    ExpansionPhase::Loading,
                    Some(obj_id),
                ),
                Some(fields) if fields.is_empty() => {
                    let no_fields = NavigationPathBuilder::extend(entry_path.clone())
                        .field(FieldIdx(0))
                        .build();
                    emit(
                        v,
                        no_fields,
                        NodeKind::NoFields,
                        ExpansionPhase::Expanded,
                        None,
                    );
                }
                Some(fields) => {
                    visited.insert(obj_id);
                    walk_fields(
                        ctx,
                        entry_path,
                        obj_id,
                        fields,
                        visited,
                        v,
                        FieldCtx::CollEntryObj,
                    );
                    visited.remove(&obj_id);
                }
            }
            walk_static_rows(ctx, entry_path, obj_id, v, StaticCtx::CollEntry);
        }
    }
}

/// Ports `emit_coll_entry_static_object_children`: like the static walker but
/// an empty expanded object emits nothing (no inert `NoFields`).
fn walk_coll_entry_static_object_children<'a>(
    ctx: &WalkCtx<'a, '_>,
    static_path: NavigationPath,
    obj_id: u64,
    visited: &mut HashSet<u64>,
    v: &mut impl TreeVisitor,
) {
    if static_path.segments().len() >= MAX_TREE_PATH_SEGMENTS {
        return;
    }
    match resolve_phase(ctx, &static_path, obj_id) {
        ExpansionPhase::Collapsed | ExpansionPhase::Failed => {}
        ExpansionPhase::Loading => {
            emit(
                v,
                static_path,
                NodeKind::Loading,
                ExpansionPhase::Loading,
                Some(obj_id),
            );
        }
        ExpansionPhase::Expanded => match ctx.data.object_fields.get(&obj_id) {
            None => emit(
                v,
                static_path,
                NodeKind::Loading,
                ExpansionPhase::Loading,
                Some(obj_id),
            ),
            Some(fields) if fields.is_empty() => {}
            Some(fields) => {
                visited.insert(obj_id);
                walk_fields(
                    ctx,
                    &static_path,
                    obj_id,
                    fields,
                    visited,
                    v,
                    FieldCtx::CollEntryStatic,
                );
                visited.remove(&obj_id);
            }
        },
    }
}

/// Ports `emit_static_rows` / `emit_collection_entry_static_rows`: the
/// `[static fields]` header, its (bounded) fields, and the overflow marker.
fn walk_static_rows<'a>(
    ctx: &WalkCtx<'a, '_>,
    parent_path: &NavigationPath,
    object_id: u64,
    v: &mut impl TreeVisitor,
    sctx: StaticCtx,
) {
    // Snapshots omit the `[static fields]` section entirely (favorites parity).
    if ctx.omit_static_section() {
        return;
    }
    let Some(static_fields) = ctx.data.object_static_fields.get(&object_id) else {
        return;
    };
    if static_fields.is_empty() {
        return;
    }
    let expanded = static_expanded(ctx, parent_path);
    let header_phase = if expanded {
        ExpansionPhase::Expanded
    } else {
        ExpansionPhase::Collapsed
    };
    emit(
        v,
        parent_path.clone(),
        NodeKind::StaticHeader,
        header_phase.clone(),
        Some(object_id),
    );
    if !expanded {
        return;
    }
    let shown = static_fields.len().min(STATIC_FIELDS_RENDER_LIMIT);
    for (si, field) in static_fields.iter().take(shown).enumerate() {
        let static_path = NavigationPathBuilder::extend(parent_path.clone())
            .static_field(StaticFieldIdx(si))
            .build();
        let sid = field_object_id(&field.value);
        let phase = resolve_phase(ctx, &static_path, sid.unwrap_or(0));
        emit(
            v,
            static_path.clone(),
            NodeKind::Static(field, si),
            phase,
            sid,
        );
        walk_static_field_ref(ctx, &field.value, static_path, v, sctx);
    }
    if static_fields.len() > STATIC_FIELDS_RENDER_LIMIT {
        let hidden = static_fields.len() - STATIC_FIELDS_RENDER_LIMIT;
        emit(
            v,
            parent_path.clone(),
            NodeKind::Overflow { hidden },
            header_phase,
            Some(object_id),
        );
    }
}

/// Descends a `[static fields]` object-ref, dispatching on the static context.
fn walk_static_field_ref<'a>(
    ctx: &WalkCtx<'a, '_>,
    value: &FieldValue,
    static_path: NavigationPath,
    v: &mut impl TreeVisitor,
    sctx: StaticCtx,
) {
    match value {
        FieldValue::ObjectRef {
            id,
            entry_count: Some(_),
            ..
        } => walk_collection(ctx, &static_path, CollectionId(*id), v),
        FieldValue::ObjectRef { id, .. } => {
            let mut visited = HashSet::new();
            match sctx {
                StaticCtx::Plain => {
                    walk_static_object_children(ctx, static_path, *id, &mut visited, v)
                }
                StaticCtx::CollEntry => {
                    walk_coll_entry_static_object_children(ctx, static_path, *id, &mut visited, v)
                }
            }
        }
        _ => {}
    }
}

/// Ports `emit_collection_children`: gates on the parent phase and loaded
/// chunks before descending, with a fresh collection-cycle set.
fn walk_collection<'a>(
    ctx: &WalkCtx<'a, '_>,
    parent_path: &NavigationPath,
    collection_id: CollectionId,
    v: &mut impl TreeVisitor,
) {
    if resolve_phase(ctx, parent_path, collection_id.0) != ExpansionPhase::Expanded {
        return;
    }
    let Some(cc) = ctx.data.collection_chunks.get(&collection_id.0) else {
        return;
    };
    let mut visited_collections = HashSet::new();
    walk_collection_inner(
        ctx,
        parent_path,
        collection_id,
        cc,
        &mut visited_collections,
        v,
    );
}

/// Ports `emit_collection_children_inner`: eager-page entries, then each chunk
/// section header and its loaded entries. Path-length and collection-cycle
/// guarded.
fn walk_collection_inner<'a>(
    ctx: &WalkCtx<'a, '_>,
    parent_path: &NavigationPath,
    collection_id: CollectionId,
    cc: &'a CollectionChunks,
    visited_collections: &mut HashSet<u64>,
    v: &mut impl TreeVisitor,
) {
    if parent_path.segments().len() >= MAX_TREE_PATH_SEGMENTS {
        return;
    }
    if !visited_collections.insert(collection_id.0) {
        return;
    }
    if let Some(page) = &cc.eager_page {
        for entry in &page.entries {
            walk_collection_entry(ctx, parent_path, collection_id, entry, v);
        }
    }
    for (offset, limit) in compute_chunk_ranges(cc.total_count) {
        // Snapshots omit unloaded chunk sections entirely (favorites parity).
        if ctx.omit_unloaded_chunks()
            && !matches!(cc.chunk_pages.get(&offset), Some(ChunkState::Loaded(_)))
        {
            continue;
        }
        let chunk_path = NavigationPathBuilder::extend(parent_path.clone())
            .collection_entry(collection_id, EntryIdx(offset))
            .build();
        let state = chunk_kind(cc, offset);
        let header = NodeKind::ChunkHeader {
            offset,
            limit,
            state,
        };
        emit(v, chunk_path, header, ExpansionPhase::Collapsed, None);
        if let Some(ChunkState::Loaded(page)) = cc.chunk_pages.get(&offset) {
            for entry in &page.entries {
                walk_collection_entry(ctx, parent_path, collection_id, entry, v);
            }
        }
    }
    visited_collections.remove(&collection_id.0);
}

fn chunk_kind(cc: &CollectionChunks, offset: usize) -> ChunkKind {
    match cc.chunk_pages.get(&offset) {
        Some(ChunkState::Loaded(_)) => ChunkKind::Loaded,
        Some(ChunkState::Loading) => ChunkKind::Loading,
        _ => ChunkKind::Collapsed,
    }
}

/// Ports `emit_collection_entry_cursor`: the entry row, then either a nested
/// collection (distinct id) or the entry object's subtree.
fn walk_collection_entry<'a>(
    ctx: &WalkCtx<'a, '_>,
    parent_path: &NavigationPath,
    collection_id: CollectionId,
    entry: &'a EntryInfo,
    v: &mut impl TreeVisitor,
) {
    let entry_path = NavigationPathBuilder::extend(parent_path.clone())
        .collection_entry(collection_id, EntryIdx(entry.index))
        .build();
    let eid = field_object_id(&entry.value);
    let phase = resolve_phase(ctx, &entry_path, eid.unwrap_or(0));
    emit(v, entry_path.clone(), NodeKind::Entry(entry), phase, eid);
    if let FieldValue::ObjectRef {
        id,
        entry_count: Some(_),
        ..
    } = &entry.value
        && *id != collection_id.0
    {
        walk_collection(ctx, &entry_path, CollectionId(*id), v);
        return;
    }
    if let FieldValue::ObjectRef { id, .. } = &entry.value {
        let mut visited = HashSet::new();
        walk_collection_entry_obj_children(ctx, &entry_path, *id, &mut visited, v);
    }
}

mod cursor_collector;
pub(crate) use cursor_collector::CursorCollector;

mod node_info;
pub(crate) use node_info::{CursorNodeInfo, CursorNodeKind, FlatCollector};

mod item_renderer;
pub(crate) use item_renderer::ItemRenderer;

mod metadata_visitor;
pub(crate) use metadata_visitor::MetadataVisitor;

#[cfg(test)]
mod tests;
