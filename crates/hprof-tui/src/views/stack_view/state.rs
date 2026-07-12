//! [`StackState`] — mutable state for the stack frame panel.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use hprof_engine::{FieldInfo, FieldValue, FrameInfo, VariableInfo, VariableValue};
use ratatui::{
    text::{Line, Span},
    widgets::{ListItem, ListState},
};

use crate::theme::THEME;
use crate::views::cursor::CursorState;

use super::expansion::ExpansionRegistry;
use super::format::{collect_descendants, compute_chunk_ranges, format_frame_label};
use super::types::{
    ChunkState, CollectionChunks, ExpansionPhase, FrameId, NavigationPath, NavigationPathBuilder,
    PathSegment, RenderCursor,
};
use crate::views::tree_render::TreeRoot;
use crate::views::tree_walk::{
    CursorNodeInfo, FlatCollector, NodeKind, TreeData, TreeNode, TreeVisitor, WalkMode, walk_tree,
};

/// Target for batch expansion via `c`.
#[derive(Debug, Clone)]
pub enum ExpandTarget {
    /// Regular object — expand via `start_object_expansion`.
    Object(u64),
    /// Collection — expand via `StartCollection` path (id, entry_count).
    Collection(u64, u64),
}

/// State for the stack frame panel.
pub struct StackState {
    // === Frames & Vars ===
    pub(super) frames: Vec<FrameInfo>,
    /// Vars per frame_id — populated on demand by `App` calling the engine.
    pub(super) vars: HashMap<u64, Vec<VariableInfo>>,
    pub(super) expanded: HashSet<u64>,
    // === Cursor & Navigation ===
    pub(super) nav: CursorState<RenderCursor>,
    // === Expansion (delegated) ===
    pub(crate) expansion: ExpansionRegistry,
    /// Bumped by frame-level mutations (`vars`/`expanded`) that change
    /// `flat_items` but do not touch [`ExpansionRegistry`]. Combined with
    /// `expansion.generation()` to key the `flat_items` memo.
    frame_epoch: u64,
    /// Memoized `flat_items` output plus the aligned [`CursorNodeInfo`] vector,
    /// keyed on `(expansion.generation(), frame_epoch)`. `RefCell` because
    /// `flat_items(&self)` must stay `&self`.
    flat_cache: RefCell<Option<FlatCache>>,
    /// Counts how many times the flat list was actually recomputed (cache
    /// misses). Used only by the memoization tests.
    #[cfg(test)]
    walk_count: std::cell::Cell<u64>,
}

/// Cached flat list generation-keyed for staleness safety.
struct FlatCache {
    /// `(expansion.generation(), frame_epoch)` at the time of computation.
    key: (u64, u64),
    /// The memoized cursor list returned by `flat_items`.
    cursors: Vec<RenderCursor>,
    /// The aligned per-row node info (same length as `cursors`).
    infos: Vec<CursorNodeInfo>,
}

impl StackState {
    /// Creates a new state for the given frames. Selects first frame.
    pub fn new(frames: Vec<FrameInfo>) -> Self {
        let cursor = if frames.is_empty() {
            RenderCursor::NoFrames
        } else {
            RenderCursor::At(NavigationPathBuilder::frame_only(FrameId(
                frames[0].frame_id,
            )))
        };
        let mut out = Self {
            frames,
            vars: HashMap::new(),
            expanded: HashSet::new(),
            nav: CursorState::new(cursor),
            expansion: ExpansionRegistry::new(),
            frame_epoch: 0,
            flat_cache: RefCell::new(None),
            #[cfg(test)]
            walk_count: std::cell::Cell::new(0),
        };
        let flat = out.flat_items();
        out.nav.sync(&flat);
        out
    }

    /// Returns the frame_id currently selected, if any.
    pub fn selected_frame_id(&self) -> Option<u64> {
        let path = self.cursor_path()?;
        let seg = path.segments().first()?;
        if let PathSegment::Frame(fid) = seg {
            Some(fid.0)
        } else {
            None
        }
    }

    /// Returns the current cursor.
    pub fn cursor(&self) -> &RenderCursor {
        self.nav.cursor()
    }

    /// Returns mutable access to ratatui list state for rendering.
    pub fn list_state_mut(&mut self) -> &mut ListState {
        self.nav.list_state_mut()
    }

    /// Returns the stack frames slice.
    pub(crate) fn frames(&self) -> &[FrameInfo] {
        &self.frames
    }

    /// Returns the vars map (keyed by `frame_id`).
    pub(crate) fn vars(&self) -> &HashMap<u64, Vec<VariableInfo>> {
        &self.vars
    }

    /// Returns the decoded object fields map.
    pub(crate) fn object_fields(&self) -> &HashMap<u64, Vec<FieldInfo>> {
        self.expansion.object_fields.as_map()
    }

    /// Returns the decoded static fields map keyed by object id.
    pub(crate) fn object_static_fields(&self) -> &HashMap<u64, Vec<FieldInfo>> {
        self.expansion.object_static_fields.as_map()
    }

    /// Returns the collection chunks map.
    pub(crate) fn collection_chunks_map(&self) -> &HashMap<u64, CollectionChunks> {
        self.expansion.collection_chunks.as_map()
    }

    /// Sets the cursor to `new_cursor` and syncs the ratatui list state.
    pub fn set_cursor(&mut self, new_cursor: RenderCursor) {
        self.nav.set_cursor_and_sync(new_cursor, &self.flat_items());
    }

    /// Returns the current visible height (set by the last render pass).
    pub fn visible_height(&self) -> usize {
        self.nav.visible_height()
    }

    /// Adjusts the list viewport so the cursor appears in the upper third.
    ///
    /// Uses the `visible_height` stored in `nav`. No-op when `visible_height == 0`.
    pub fn scroll_to_cursor(&mut self) {
        let vh = self.nav.visible_height();
        let items = self.flat_items();
        self.nav.scroll_to_cursor(&items, vh);
    }

    // === Path helpers ===

    /// Extracts the `NavigationPath` from the current cursor, if any.
    fn cursor_path(&self) -> Option<&NavigationPath> {
        match self.nav.cursor() {
            RenderCursor::NoFrames => None,
            RenderCursor::At(p)
            | RenderCursor::LoadingNode(p)
            | RenderCursor::FailedNode(p)
            | RenderCursor::CyclicNode(p)
            | RenderCursor::SectionHeader(p)
            | RenderCursor::OverflowRow(p)
            | RenderCursor::InfoRow(p) => Some(p),
            RenderCursor::ChunkSection(p, _) => Some(p),
        }
    }

    /// Resolves the root object_id for a Var segment.
    fn var_object_id(&self, frame_id: u64, var_idx: usize) -> Option<u64> {
        let vars = self.vars.get(&frame_id)?;
        let var = vars.get(var_idx)?;
        if let VariableValue::ObjectRef { id, .. } = var.value {
            Some(id)
        } else {
            None
        }
    }

    /// Resolves the `object_id` at the end of `field_segs` starting from `root_id`.
    ///
    /// Walks field indices through `object_fields`.
    fn resolve_field_chain(&self, root_id: u64, field_segs: &[PathSegment]) -> Option<u64> {
        let mut current = root_id;
        for seg in field_segs {
            match seg {
                PathSegment::Field(fi) => {
                    let fields = self.expansion.object_fields.get(&current)?;
                    let field = fields.get(fi.0)?;
                    if let FieldValue::ObjectRef { id, .. } = field.value {
                        current = id;
                    } else {
                        return None;
                    }
                }
                PathSegment::CollectionEntry(cid, ei) => {
                    let cc = self.expansion.collection_chunks.get(&cid.0)?;
                    let entry = cc.find_entry(ei.0)?;
                    if let FieldValue::ObjectRef { id, .. } = &entry.value {
                        current = *id;
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        Some(current)
    }

    /// Given an `At(path)` cursor, resolves the object context:
    /// `(frame_id, root_object_id, segments_after_var)` where segments_after_var
    /// are all segments after the first two (Frame, Var).
    fn resolve_at_path_context<'a>(
        &self,
        path: &'a NavigationPath,
    ) -> Option<(u64, u64, &'a [PathSegment])> {
        let segs = path.segments();
        let frame_id = match segs.first()? {
            PathSegment::Frame(fid) => fid.0,
            _ => return None,
        };
        if segs.len() < 2 {
            return None;
        }
        let var_idx = match &segs[1] {
            PathSegment::Var(vi) => vi.0,
            _ => return None,
        };
        let root_id = self.var_object_id(frame_id, var_idx)?;
        Some((frame_id, root_id, &segs[2..]))
    }

    // === selected_* methods (derive from RenderCursor path) ===

    /// Returns the `object_id` if the cursor is on an `ObjectRef` var.
    pub fn selected_object_id(&self) -> Option<u64> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        let segs = path.segments();
        if segs.len() != 2 {
            return None;
        }
        let (frame_id, root_id, _) = self.resolve_at_path_context(path)?;
        let _ = frame_id;
        Some(root_id)
    }

    /// Returns `Some(entry_count)` if the currently selected variable is a collection.
    pub fn selected_var_entry_count(&self) -> Option<u64> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        let segs = path.segments();
        if segs.len() != 2 {
            return None;
        }
        let frame_id = match segs[0] {
            PathSegment::Frame(fid) => fid.0,
            _ => return None,
        };
        let var_idx = match segs[1] {
            PathSegment::Var(vi) => vi.0,
            _ => return None,
        };
        let vars = self.vars.get(&frame_id)?;
        let var = vars.get(var_idx)?;
        if let VariableValue::ObjectRef { entry_count, .. } = &var.value {
            *entry_count
        } else {
            None
        }
    }

    /// Returns the object_id if the cursor is on a loading/failed/empty pseudo-node.
    pub fn selected_loading_object_id(&self) -> Option<u64> {
        let path = match self.nav.cursor() {
            RenderCursor::LoadingNode(p) => p,
            RenderCursor::FailedNode(p) => p,
            _ => return None,
        };
        self.object_id_from_last_segment(path)
    }

    /// Resolves the object_id associated with the deepest object-reference segment.
    fn object_id_from_last_segment(&self, path: &NavigationPath) -> Option<u64> {
        let segs = path.segments();
        let frame_id = match segs.first()? {
            PathSegment::Frame(fid) => fid.0,
            _ => return None,
        };
        if segs.len() < 2 {
            return None;
        }
        let var_idx = match &segs[1] {
            PathSegment::Var(vi) => vi.0,
            _ => return None,
        };
        let root_id = self.var_object_id(frame_id, var_idx)?;
        if segs.len() == 2 {
            return Some(root_id);
        }
        // Walk up to the parent of the last segment to find the owning object.
        let parent_segs = &segs[2..segs.len().saturating_sub(1)];
        self.resolve_field_chain(root_id, parent_segs)
    }

    /// Returns `(object_id, entry_count)` if cursor is on an `ObjectRef` field
    /// pointing to a collection.
    pub fn selected_field_collection_info(&self) -> Option<(u64, u64)> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        let segs = path.segments();
        let last = segs.last()?;
        let PathSegment::Field(fi) = last else {
            return None;
        };
        let (_, root_id, depth_segs) = self.resolve_at_path_context(path)?;
        let parent_segs = &depth_segs[..depth_segs.len().saturating_sub(1)];
        let parent_id = self
            .resolve_field_chain(root_id, parent_segs)
            .unwrap_or(root_id);
        let fields = self.expansion.object_fields.get(&parent_id)?;
        let field = fields.get(fi.0)?;
        if let FieldValue::ObjectRef {
            id,
            entry_count: Some(ec),
            ..
        } = field.value
            && ec > 0
        {
            Some((id, ec))
        } else {
            None
        }
    }

    /// Returns the `ObjectRef` id for the field under cursor if it is an
    /// expandable `ObjectRef` (excludes empty collections).
    pub fn selected_field_ref_id(&self) -> Option<u64> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        let segs = path.segments();
        let last = segs.last()?;
        let PathSegment::Field(fi) = last else {
            return None;
        };
        let (_, root_id, depth_segs) = self.resolve_at_path_context(path)?;
        let parent_segs = &depth_segs[..depth_segs.len().saturating_sub(1)];
        let parent_id = self
            .resolve_field_chain(root_id, parent_segs)
            .unwrap_or(root_id);
        let fields = self.expansion.object_fields.get(&parent_id)?;
        let field = fields.get(fi.0)?;
        match field.value {
            FieldValue::ObjectRef {
                entry_count: Some(0),
                ..
            } => None,
            FieldValue::ObjectRef { id, .. } => Some(id),
            _ => None,
        }
    }

    /// Returns `(object_id, entry_count)` when on a static field pointing to collection.
    pub fn selected_static_field_collection_info(&self) -> Option<(u64, u64)> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        self.static_field_value_info(path, |f| {
            if let FieldValue::ObjectRef {
                id,
                entry_count: Some(ec),
                ..
            } = f.value
                && ec > 0
            {
                Some((id, ec))
            } else {
                None
            }
        })
    }

    /// Returns the `ObjectRef` id when cursor is on a static field
    /// pointing to an expandable object (excludes empty collections).
    pub fn selected_static_field_ref_id(&self) -> Option<u64> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        self.static_field_value_info(path, |f| match f.value {
            FieldValue::ObjectRef {
                entry_count: Some(0),
                ..
            } => None,
            FieldValue::ObjectRef { id, .. } => Some(id),
            _ => None,
        })
    }

    /// Resolves a static field value for an `At(path)` where the last seg is `StaticField`.
    fn static_field_value_info<T>(
        &self,
        path: &NavigationPath,
        extract: impl Fn(&FieldInfo) -> Option<T>,
    ) -> Option<T> {
        let segs = path.segments();
        let last = segs.last()?;
        let PathSegment::StaticField(si) = last else {
            return None;
        };
        // Owner is the object at the parent path.
        let (_, root_id, depth_segs) = self.resolve_at_path_context(path)?;
        let parent_depth_segs = &depth_segs[..depth_segs.len().saturating_sub(1)];
        let owner_id = self
            .resolve_field_chain(root_id, parent_depth_segs)
            .unwrap_or(root_id);
        let static_fields = self.expansion.object_static_fields.get(&owner_id)?;
        let field = static_fields.get(si.0)?;
        extract(field)
    }

    /// Returns `(object_id, entry_count)` when on a static object sub-field.
    pub fn selected_static_obj_field_collection_info(&self) -> Option<(u64, u64)> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        self.static_obj_field_info(path, |f| {
            if let FieldValue::ObjectRef {
                id,
                entry_count: Some(ec),
                ..
            } = f.value
                && id != 0
                && ec > 0
            {
                Some((id, ec))
            } else {
                None
            }
        })
    }

    /// Returns the `ObjectRef` id when on a static object sub-field.
    pub fn selected_static_obj_field_ref_id(&self) -> Option<u64> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        self.static_obj_field_info(path, |f| {
            if let FieldValue::ObjectRef { id, .. } = f.value {
                Some(id)
            } else {
                None
            }
        })
    }

    /// Resolves the field info for `At(path)` in the static object subtree.
    ///
    /// Path layout: `[Frame, Var, ...fields..., StaticField(si), ...obj_fields...]`
    fn static_obj_field_info<T>(
        &self,
        path: &NavigationPath,
        extract: impl Fn(&FieldInfo) -> Option<T>,
    ) -> Option<T> {
        let segs = path.segments();
        // Find the StaticField segment and the last Field segment after it.
        let static_pos = segs
            .iter()
            .rposition(|s| matches!(s, PathSegment::StaticField(_)))?;
        let PathSegment::StaticField(si) = &segs[static_pos] else {
            return None;
        };

        // Object that owns the static field is at segs[..static_pos].
        let (_, root_id, depth_segs) = self.resolve_at_path_context(path)?;
        let pre_static = if static_pos >= 2 {
            &depth_segs[..static_pos - 2]
        } else {
            &[][..]
        };
        let static_owner_id = self
            .resolve_field_chain(root_id, pre_static)
            .unwrap_or(root_id);
        let static_fields = self.expansion.object_static_fields.get(&static_owner_id)?;
        let static_field = static_fields.get(si.0)?;
        let FieldValue::ObjectRef {
            id: static_root_id, ..
        } = static_field.value
        else {
            return None;
        };

        // Remaining path after the static field index.
        let obj_segs = &segs[static_pos + 1..];
        if obj_segs.is_empty() {
            return None;
        }
        let parent_segs = &obj_segs[..obj_segs.len().saturating_sub(1)];
        let parent_id = self
            .resolve_field_chain(static_root_id, parent_segs)
            .unwrap_or(static_root_id);
        let last = obj_segs.last()?;
        let PathSegment::Field(fi) = last else {
            return None;
        };
        let fields = self.expansion.object_fields.get(&parent_id)?;
        let field = fields.get(fi.0)?;
        extract(field)
    }

    /// Returns `Some(entry_count)` if cursor is on a collection entry that is
    /// itself a collection.
    pub fn selected_collection_entry_count(&self) -> Option<u64> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        let last = path.segments().last()?;
        let PathSegment::CollectionEntry(cid, ei) = last else {
            return None;
        };
        let cc = self.expansion.collection_chunks.get(&cid.0)?;
        let entry = cc.find_entry(ei.0)?;
        if let FieldValue::ObjectRef { entry_count, .. } = &entry.value {
            *entry_count
        } else {
            None
        }
    }

    /// Returns `(collection_id, chunk_offset, chunk_limit)` if cursor is on a chunk section.
    pub fn selected_chunk_info(&self) -> Option<(u64, usize, usize)> {
        let RenderCursor::ChunkSection(path, offset) = self.nav.cursor() else {
            return None;
        };
        let last = path.segments().last()?;
        let PathSegment::CollectionEntry(cid, _) = last else {
            return None;
        };
        let cc = self.expansion.collection_chunks.get(&cid.0)?;
        let ranges = compute_chunk_ranges(cc.total_count);
        let limit = ranges
            .iter()
            .find(|(o, _)| *o == offset.0)
            .map(|(_, l)| *l)?;
        Some((cid.0, offset.0, limit))
    }

    /// Returns the `ObjectRef` id when cursor is on a
    /// `CollectionEntry` with an expandable `ObjectRef`
    /// (excludes empty collections).
    pub fn selected_collection_entry_ref_id(&self) -> Option<u64> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        let last = path.segments().last()?;
        let PathSegment::CollectionEntry(cid, ei) = last else {
            return None;
        };
        let cc = self.expansion.collection_chunks.get(&cid.0)?;
        let entry = cc.find_entry(ei.0)?;
        match &entry.value {
            FieldValue::ObjectRef {
                entry_count: Some(0),
                ..
            } => None,
            FieldValue::ObjectRef { id, .. } => Some(*id),
            _ => None,
        }
    }

    /// Returns `(object_id, entry_count)` when on a collection-entry object field
    /// pointing to a collection.
    pub fn selected_collection_entry_obj_field_collection_info(&self) -> Option<(u64, u64)> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        self.coll_entry_obj_field_info(path, |f| {
            if let FieldValue::ObjectRef {
                id,
                entry_count: Some(ec),
                ..
            } = f.value
                && id != 0
                && ec > 0
            {
                Some((id, ec))
            } else {
                None
            }
        })
    }

    /// Returns the `ObjectRef` id when on a collection-entry object field.
    pub fn selected_collection_entry_obj_field_ref_id(&self) -> Option<u64> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        self.coll_entry_obj_field_info(path, |f| {
            if let FieldValue::ObjectRef { id, .. } = f.value {
                // Detect cycle: field points to an ancestor object in this path.
                if self.coll_entry_path_contains_object(path, id) {
                    None
                } else {
                    Some(id)
                }
            } else {
                None
            }
        })
    }

    /// Returns true if `object_id` appears in any `CollectionEntry` or root Var
    /// ancestor of `path`, indicating a cycle.
    fn coll_entry_path_contains_object(&self, path: &NavigationPath, object_id: u64) -> bool {
        let segs = path.segments();
        // Check each CollectionEntry's entry object in the path.
        for seg in segs.iter() {
            if let PathSegment::CollectionEntry(cid, ei) = seg
                && let Some(cc) = self.expansion.collection_chunks.get(&cid.0)
                && let Some(entry) = cc.find_entry(ei.0)
                && let FieldValue::ObjectRef { id: eid, .. } = entry.value
                && eid == object_id
            {
                return true;
            }
        }
        false
    }

    /// Resolves field info for `At(path)` where the path goes through a
    /// `CollectionEntry` and then `Field` segments.
    ///
    /// Path layout: `[Frame, Var, ...fields..., CollectionEntry(cid, ei), ...obj_fields...]`
    fn coll_entry_obj_field_info<T>(
        &self,
        path: &NavigationPath,
        extract: impl Fn(&FieldInfo) -> Option<T>,
    ) -> Option<T> {
        let segs = path.segments();
        let entry_pos = segs
            .iter()
            .rposition(|s| matches!(s, PathSegment::CollectionEntry(_, _)))?;
        let PathSegment::CollectionEntry(cid, ei) = &segs[entry_pos] else {
            return None;
        };
        let cc = self.expansion.collection_chunks.get(&cid.0)?;
        let entry = cc.find_entry(ei.0)?;
        let FieldValue::ObjectRef { id: entry_root, .. } = &entry.value else {
            return None;
        };

        let obj_segs = &segs[entry_pos + 1..];
        if obj_segs.is_empty() {
            return None;
        }
        let parent_segs = &obj_segs[..obj_segs.len().saturating_sub(1)];
        let parent_id = self
            .resolve_field_chain(*entry_root, parent_segs)
            .unwrap_or(*entry_root);
        let last = obj_segs.last()?;
        let PathSegment::Field(fi) = last else {
            return None;
        };
        let fields = self.expansion.object_fields.get(&parent_id)?;
        let field = fields.get(fi.0)?;
        extract(field)
    }

    /// Returns `(object_id, entry_count)` when on a collection-entry static field.
    pub fn selected_collection_entry_static_field_collection_info(&self) -> Option<(u64, u64)> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        self.coll_entry_static_field_info(path, |f| {
            if let FieldValue::ObjectRef {
                id,
                entry_count: Some(ec),
                ..
            } = f.value
                && id != 0
                && ec > 0
            {
                Some((id, ec))
            } else {
                None
            }
        })
    }

    /// Returns the `ObjectRef` id when on a collection-entry static field.
    pub fn selected_collection_entry_static_field_ref_id(&self) -> Option<u64> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        self.coll_entry_static_field_info(path, |f| {
            if let FieldValue::ObjectRef { id, .. } = f.value {
                Some(id)
            } else {
                None
            }
        })
    }

    /// Resolves static field info for a path that goes through CollectionEntry + StaticField.
    fn coll_entry_static_field_info<T>(
        &self,
        path: &NavigationPath,
        extract: impl Fn(&FieldInfo) -> Option<T>,
    ) -> Option<T> {
        let segs = path.segments();
        let static_pos = segs
            .iter()
            .rposition(|s| matches!(s, PathSegment::StaticField(_)))?;
        let PathSegment::StaticField(si) = &segs[static_pos] else {
            return None;
        };

        // Find the CollectionEntry that precedes the StaticField.
        let entry_pos = segs[..static_pos]
            .iter()
            .rposition(|s| matches!(s, PathSegment::CollectionEntry(_, _)))?;
        let PathSegment::CollectionEntry(cid, ei) = &segs[entry_pos] else {
            return None;
        };
        let cc = self.expansion.collection_chunks.get(&cid.0)?;
        let entry = cc.find_entry(ei.0)?;
        let FieldValue::ObjectRef { id: entry_root, .. } = &entry.value else {
            return None;
        };

        // Walk from entry_root through obj_segs (Field segs between entry and static).
        let obj_segs = &segs[entry_pos + 1..static_pos];
        let owner_id = self
            .resolve_field_chain(*entry_root, obj_segs)
            .unwrap_or(*entry_root);
        let static_fields = self.expansion.object_static_fields.get(&owner_id)?;
        let field = static_fields.get(si.0)?;
        extract(field)
    }

    /// Returns `(object_id, entry_count)` when on a collection-entry static object sub-field.
    pub fn selected_collection_entry_static_obj_field_collection_info(&self) -> Option<(u64, u64)> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        self.coll_entry_static_obj_field_info(path, |f| {
            if let FieldValue::ObjectRef {
                id,
                entry_count: Some(ec),
                ..
            } = f.value
                && id != 0
                && ec > 0
            {
                Some((id, ec))
            } else {
                None
            }
        })
    }

    /// Returns the `ObjectRef` id when on a collection-entry static object sub-field.
    pub fn selected_collection_entry_static_obj_field_ref_id(&self) -> Option<u64> {
        let RenderCursor::At(path) = self.nav.cursor() else {
            return None;
        };
        self.coll_entry_static_obj_field_info(path, |f| {
            if let FieldValue::ObjectRef { id, .. } = f.value {
                Some(id)
            } else {
                None
            }
        })
    }

    /// Resolves field info for a path through CollectionEntry + StaticField + Field.
    fn coll_entry_static_obj_field_info<T>(
        &self,
        path: &NavigationPath,
        extract: impl Fn(&FieldInfo) -> Option<T>,
    ) -> Option<T> {
        let segs = path.segments();
        let static_pos = segs
            .iter()
            .rposition(|s| matches!(s, PathSegment::StaticField(_)))?;
        let PathSegment::StaticField(si) = &segs[static_pos] else {
            return None;
        };

        // Find CollectionEntry before StaticField.
        let entry_pos = segs[..static_pos]
            .iter()
            .rposition(|s| matches!(s, PathSegment::CollectionEntry(_, _)))?;
        let PathSegment::CollectionEntry(cid, ei) = &segs[entry_pos] else {
            return None;
        };
        let cc = self.expansion.collection_chunks.get(&cid.0)?;
        let entry = cc.find_entry(ei.0)?;
        let FieldValue::ObjectRef { id: entry_root, .. } = &entry.value else {
            return None;
        };

        let obj_segs = &segs[entry_pos + 1..static_pos];
        let owner_id = self
            .resolve_field_chain(*entry_root, obj_segs)
            .unwrap_or(*entry_root);
        let static_fields = self.expansion.object_static_fields.get(&owner_id)?;
        let static_field = static_fields.get(si.0)?;
        let FieldValue::ObjectRef {
            id: static_root, ..
        } = static_field.value
        else {
            return None;
        };

        let static_obj_segs = &segs[static_pos + 1..];
        if static_obj_segs.is_empty() {
            return None;
        }
        let parent_segs = &static_obj_segs[..static_obj_segs.len().saturating_sub(1)];
        let parent_id = self
            .resolve_field_chain(static_root, parent_segs)
            .unwrap_or(static_root);
        let last = static_obj_segs.last()?;
        let PathSegment::Field(fi) = last else {
            return None;
        };
        let fields = self.expansion.object_fields.get(&parent_id)?;
        let field = fields.get(fi.0)?;
        extract(field)
    }

    /// Returns the [`ChunkState`] for a specific chunk.
    pub fn chunk_state(&self, collection_id: u64, chunk_offset: usize) -> Option<&ChunkState> {
        self.expansion.chunk_state(collection_id, chunk_offset)
    }

    /// Returns the logical parent cursor for the current position, or `None`
    /// if at the top level (Frame-only or NoFrames).
    pub fn parent_cursor(&self) -> Option<RenderCursor> {
        // SectionHeader path == the parent object's path.
        // "Navigate to parent" means the object row itself, not its grandparent.
        if let RenderCursor::SectionHeader(p) = self.nav.cursor() {
            return Some(RenderCursor::At(p.clone()));
        }
        let path = self.cursor_path()?;
        let parent = path.parent()?;
        Some(RenderCursor::At(parent))
    }

    /// If cursor is inside a collection, returns `(collection_id, restore_cursor)`
    /// so the caller can collapse the collection and restore cursor position.
    pub fn cursor_collection_id(&self) -> Option<(u64, RenderCursor)> {
        let path = self.cursor_path()?;
        // Find innermost CollectionEntry in path (last one = deepest nesting level).
        let coll_seg_pos = path
            .segments()
            .iter()
            .rposition(|s| matches!(s, PathSegment::CollectionEntry(_, _)))?;
        let PathSegment::CollectionEntry(cid, _) = &path.segments()[coll_seg_pos] else {
            return None;
        };
        // Restore cursor is the path up to (not including) the CollectionEntry.
        let restore_path_segs = path.segments()[..coll_seg_pos].to_vec();
        let restore_cursor = if restore_path_segs.len() == 1 {
            // At frame level
            RenderCursor::At(NavigationPathBuilder::frame_only(
                if let PathSegment::Frame(fid) = &restore_path_segs[0] {
                    *fid
                } else {
                    return None;
                },
            ))
        } else {
            RenderCursor::At(NavigationPath::from_segments(restore_path_segs))
        };
        Some((cid.0, restore_cursor))
    }

    /// Returns the expansion phase for `path` (defaults to `Collapsed`).
    pub fn expansion_state_for_path(&self, path: &NavigationPath) -> ExpansionPhase {
        self.expansion.expansion_state(path)
    }

    /// Marks a path as loading (called by App on expansion
    /// start).
    pub fn set_expansion_loading(&mut self, path: &NavigationPath) {
        self.expansion
            .expansion_phases
            .insert(path.clone(), ExpansionPhase::Loading);
    }

    /// Marks a path+object expansion as complete.
    pub fn set_expansion_done_at_path(
        &mut self,
        path: &NavigationPath,
        object_id: u64,
        fields: Vec<FieldInfo>,
    ) {
        self.expansion.set_expansion_done(path, object_id, fields);
        self.expansion.object_static_fields.remove(&object_id);
        self.nav.sync(&self.flat_items());
    }

    /// Stores resolved static fields for an expanded object.
    pub fn set_static_fields(&mut self, object_id: u64, fields: Vec<FieldInfo>) {
        dbg_log!(
            "set_static_fields(0x{:X}): incoming_count={}",
            object_id,
            fields.len()
        );
        if fields.is_empty() {
            self.expansion.object_static_fields.remove(&object_id);
            dbg_log!("set_static_fields(0x{:X}): removed", object_id);
        } else {
            self.expansion
                .object_static_fields
                .insert(object_id, fields);
            dbg_log!("set_static_fields(0x{:X}): stored", object_id);
        }
        self.nav.sync(&self.flat_items());
    }

    /// Marks an expansion as failed with an error message.
    ///
    /// Stores the error by `object_id` (data cache) and sets the
    /// phase by `path`.
    pub fn set_expansion_failed(&mut self, path: &NavigationPath, object_id: u64, error: String) {
        self.expansion.object_errors.insert(object_id, error);
        self.expansion.object_static_fields.remove(&object_id);
        self.expansion
            .expansion_phases
            .insert(path.clone(), ExpansionPhase::Failed);
        // The cursor may be on a LoadingNode — recover it.
        let flat = self.flat_items();
        if !flat.iter().any(|c| c == self.nav.cursor()) {
            // Try At(same_path) first, then parent.
            if let Some(path) = self.cursor_path().cloned() {
                let same = RenderCursor::At(path);
                if flat.contains(&same) {
                    self.nav.set_cursor_and_sync(same, &flat);
                    return;
                }
            }
            if let Some(parent) = self.parent_cursor()
                && flat.contains(&parent)
            {
                self.nav.set_cursor_and_sync(parent, &flat);
                return;
            }
        }
        self.nav.sync(&flat);
    }

    /// Cancels a loading expansion — reverts to `Collapsed`.
    pub fn cancel_expansion(&mut self, path: &NavigationPath) {
        self.expansion.collapse_at_path(path);
    }

    /// Collapses an expanded object at a given path.
    pub fn collapse_object(&mut self, path: &NavigationPath) {
        self.expansion.collapse_at_path(path);
    }

    /// Collapses an object by ID — clears data caches.
    ///
    /// Does not remove `expansion_phases` entries (orphaned
    /// phases are harmless since they are gated by
    /// `object_fields` presence in the renderer).
    pub fn collapse_object_by_id(&mut self, object_id: u64) {
        self.expansion.collapse_all_for_object(object_id);
    }

    /// Returns whether the `[static fields]` section at
    /// `path` is expanded.
    pub fn is_static_section_expanded(&self, path: &NavigationPath) -> bool {
        self.expansion.is_static_section_expanded(path)
    }

    /// Toggles the `[static fields]` section, resyncs nav
    /// and restores cursor to the section header.
    pub fn toggle_static_section(&mut self, path: &NavigationPath) {
        self.expansion.toggle_static_section(path);
        let flat = self.flat_items();
        self.nav.sync(&flat);
        self.nav
            .set_cursor_and_sync(RenderCursor::SectionHeader(path.clone()), &flat);
    }

    /// Recursively collapses the target path and all
    /// descendant paths.
    ///
    /// Data cache entries become orphaned and will be
    /// cleaned by LRU eviction.
    pub fn collapse_object_recursive(&mut self, path: &NavigationPath) {
        self.expansion.collapse_at_path(path);
        self.resync_cursor_after_collapse();
    }

    /// If the current cursor is no longer in the flat list, fall back to parent.
    fn resync_cursor_after_collapse(&mut self) {
        let flat = self.flat_items();
        if flat.contains(self.nav.cursor()) {
            return;
        }
        if let Some(parent) = self.parent_cursor()
            && flat.contains(&parent)
        {
            self.nav.set_cursor_and_sync(parent, &flat);
            return;
        }
        // Fall back to first interactive item.
        if let Some(idx) = Self::first_interactive_index(&flat) {
            self.nav.set_cursor_and_sync(flat[idx].clone(), &flat);
        } else {
            self.nav.sync(&flat);
        }
    }

    /// Loads vars for `frame_id` into internal cache and toggles expand/collapse.
    pub fn toggle_expand(&mut self, frame_id: u64, vars: Vec<VariableInfo>) {
        // Both branches mutate `expanded`/`vars`, which feed `flat_items` but
        // live outside `ExpansionRegistry`; bump the frame epoch so the memo is
        // invalidated even when the registry generation is unchanged.
        self.frame_epoch += 1;
        if self.expanded.contains(&frame_id) {
            self.expanded.remove(&frame_id);
            // Recursively collapse any expanded objects in this frame's
            // vars — without per-object resync (single sync at the end).
            if let Some(cached_vars) = self.vars.get(&frame_id) {
                let object_ids: Vec<u64> = cached_vars
                    .iter()
                    .filter_map(|v| {
                        if let VariableValue::ObjectRef { id, .. } = v.value {
                            Some(id)
                        } else {
                            None
                        }
                    })
                    .collect();
                for oid in object_ids {
                    let mut to_remove: Vec<u64> = Vec::new();
                    let mut visited: HashSet<u64> = HashSet::new();
                    collect_descendants(
                        oid,
                        &self.expansion.object_fields,
                        &mut visited,
                        &mut to_remove,
                    );
                    for id in to_remove {
                        self.collapse_object_by_id(id);
                    }
                }
            }
            // Clear path-based expansion phases and static section state
            // for this frame.
            let fid = FrameId(frame_id);
            self.expansion
                .expansion_phases
                .retain(|p, _| p.segments().first() != Some(&PathSegment::Frame(fid)));
            self.expansion
                .static_section_expanded
                .retain(|p| p.segments().first() != Some(&PathSegment::Frame(fid)));
            let flat = self.flat_items();
            // Reset cursor to frame row when collapsing from
            // inside.
            if let Some(path) = self.cursor_path()
                && let Some(PathSegment::Frame(fid)) = path.segments().first().cloned()
                && fid.0 == frame_id
            {
                let frame_path = NavigationPathBuilder::frame_only(fid);
                self.nav
                    .set_cursor_and_sync(RenderCursor::At(frame_path), &flat);
            } else {
                self.nav.sync(&flat);
            }
        } else {
            self.vars.insert(frame_id, vars);
            self.expanded.insert(frame_id);
            self.nav.sync(&self.flat_items());
        }
    }

    /// Returns whether `frame_id` is currently expanded.
    pub fn is_expanded(&self, frame_id: u64) -> bool {
        self.expanded.contains(&frame_id)
    }

    /// Returns whether vars for `frame_id` are already cached.
    pub fn has_cached_vars(&self, frame_id: u64) -> bool {
        self.vars.contains_key(&frame_id)
    }

    /// Marks a path as `Expanded` without re-inserting field data.
    ///
    /// Used when the object's fields are already cached (expanded at
    /// a different path) to avoid LRU re-insertion panics.
    /// Marks a path as `Expanded` without re-inserting field data.
    ///
    /// Caller must call [`sync_nav`] after all paths are marked.
    pub fn mark_path_expanded(&mut self, path: &NavigationPath) {
        self.expansion
            .expansion_phases
            .insert(path.clone(), ExpansionPhase::Expanded);
    }

    /// Syncs cursor with current flat_items. Call after batch
    /// mutations to expansion_phases.
    pub fn sync_nav(&mut self) {
        self.nav.sync(&self.flat_items());
    }

    /// Resolves the expandable target at `path`.
    ///
    /// Walks through vars and fields caches following path segments.
    /// Returns `None` for primitives or unknown paths.
    pub(crate) fn expand_target_at_path(&self, path: &NavigationPath) -> Option<ExpandTarget> {
        let segs = path.segments();
        if segs.len() < 2 {
            return None;
        }
        let PathSegment::Frame(fid) = segs[0] else {
            return None;
        };
        let PathSegment::Var(vidx) = segs[1] else {
            return None;
        };
        let vars = self.vars.get(&fid.0)?;
        let var = vars.get(vidx.0)?;
        let VariableValue::ObjectRef {
            id, entry_count, ..
        } = var.value
        else {
            return None;
        };
        if segs.len() == 2 {
            return Some(match entry_count {
                Some(ec) => ExpandTarget::Collection(id, ec),
                None => ExpandTarget::Object(id),
            });
        }
        let mut oid = id;
        let last_idx = segs.len() - 1;
        for (i, seg) in segs[2..].iter().enumerate() {
            let is_last = (i + 2) == last_idx;
            match seg {
                PathSegment::Field(fidx) => {
                    let fields = self.expansion.object_fields.get(&oid)?;
                    let field = fields.get(fidx.0)?;
                    let FieldValue::ObjectRef {
                        id, entry_count, ..
                    } = field.value
                    else {
                        return None;
                    };
                    if is_last {
                        return Some(match entry_count {
                            Some(ec) => ExpandTarget::Collection(id, ec),
                            None => ExpandTarget::Object(id),
                        });
                    }
                    oid = id;
                }
                PathSegment::CollectionEntry(cid, eidx) => {
                    let cc = self.expansion.collection_chunks.get(&cid.0)?;
                    let entry = cc.find_entry(eidx.0)?;
                    match &entry.value {
                        FieldValue::ObjectRef {
                            id,
                            entry_count: Some(ec),
                            ..
                        } if is_last => {
                            return Some(ExpandTarget::Collection(*id, *ec));
                        }
                        FieldValue::ObjectRef {
                            id,
                            entry_count: None,
                            ..
                        } => oid = *id,
                        _ => return None,
                    }
                    if is_last {
                        return Some(ExpandTarget::Object(oid));
                    }
                }
                _ => return None,
            }
        }
        Some(ExpandTarget::Object(oid))
    }

    /// Returns collapsed expandable objects visible under `anchor`.
    ///
    /// If `anchor` itself is collapsed and expandable, returns just it.
    /// Otherwise finds visible descendants whose path starts with
    /// `anchor`'s segments and that are collapsed expandable ObjectRefs.
    pub fn collapsed_expandable_at(
        &self,
        anchor: &NavigationPath,
    ) -> Vec<(ExpandTarget, NavigationPath)> {
        // If anchor itself is collapsed, just return it.
        if self.expansion_state_for_path(anchor) == ExpansionPhase::Collapsed
            && let Some(target) = self.expand_target_at_path(anchor)
        {
            return vec![(target, anchor.clone())];
        }
        // If anchor is a collection (expanded or not), stop here —
        // don't recurse into collection entries automatically.
        if let Some(ExpandTarget::Collection(..)) = self.expand_target_at_path(anchor) {
            return vec![];
        }
        // Find collapsed descendants.
        let anchor_segs = anchor.segments();
        let anchor_len = anchor_segs.len();
        let flat = self.flat_items();
        let mut result = Vec::new();
        for cursor in &flat {
            let RenderCursor::At(path) = cursor else {
                continue;
            };
            let segs = path.segments();
            if segs.len() <= anchor_len {
                continue;
            }
            if segs[..anchor_len] != *anchor_segs {
                continue;
            }
            // Stop at collection boundaries: if the descendant
            // part of the path crosses a CollectionEntry, it's
            // behind a collection frontier — skip it.
            let crosses_collection = segs[anchor_len..]
                .iter()
                .any(|s| matches!(s, PathSegment::CollectionEntry(..)));
            if crosses_collection {
                continue;
            }
            if self.expansion_state_for_path(path) != ExpansionPhase::Collapsed {
                continue;
            }
            if let Some(target) = self.expand_target_at_path(path) {
                // Skip collections in descendant search — they
                // must be opened explicitly (cursor directly on them).
                if matches!(target, ExpandTarget::Collection(..)) {
                    continue;
                }
                result.push((target, path.clone()));
            }
        }
        result
    }

    /// Re-expands a previously collapsed frame using cached vars.
    pub fn re_expand_frame(&mut self, frame_id: u64) {
        // Mutates `expanded` (outside the registry); bump the frame epoch.
        self.frame_epoch += 1;
        self.expanded.insert(frame_id);
        self.nav.sync(&self.flat_items());
    }

    fn is_non_interactive_cursor(cursor: &RenderCursor) -> bool {
        matches!(cursor, RenderCursor::OverflowRow(_))
    }

    fn first_interactive_index(flat: &[RenderCursor]) -> Option<usize> {
        flat.iter()
            .position(|c| !Self::is_non_interactive_cursor(c))
    }

    fn last_interactive_index(flat: &[RenderCursor]) -> Option<usize> {
        flat.iter()
            .rposition(|c| !Self::is_non_interactive_cursor(c))
    }

    fn next_interactive_index(flat: &[RenderCursor], current: usize) -> Option<usize> {
        ((current + 1)..flat.len()).find(|&idx| !Self::is_non_interactive_cursor(&flat[idx]))
    }

    fn prev_interactive_index(flat: &[RenderCursor], current: usize) -> Option<usize> {
        if current == 0 {
            return None;
        }
        (0..current)
            .rev()
            .find(|&idx| !Self::is_non_interactive_cursor(&flat[idx]))
    }

    fn snap_cursor_to_interactive(&mut self, flat: &[RenderCursor], prefer_down: bool) {
        let Some(current_idx) = flat.iter().position(|c| c == self.nav.cursor()) else {
            if let Some(idx) = Self::first_interactive_index(flat) {
                self.nav.set_cursor_and_sync(flat[idx].clone(), flat);
            }
            return;
        };
        if !Self::is_non_interactive_cursor(&flat[current_idx]) {
            return;
        }
        let preferred = if prefer_down {
            Self::next_interactive_index(flat, current_idx)
        } else {
            Self::prev_interactive_index(flat, current_idx)
        };
        let fallback = if prefer_down {
            Self::prev_interactive_index(flat, current_idx)
        } else {
            Self::next_interactive_index(flat, current_idx)
        };
        if let Some(idx) = preferred.or(fallback) {
            self.nav.set_cursor_and_sync(flat[idx].clone(), flat);
        }
    }

    /// Moves the cursor one step down.
    pub fn move_down(&mut self) {
        let flat = self.flat_items();
        if flat.is_empty() {
            return;
        }
        let current_idx = flat
            .iter()
            .position(|c| c == self.nav.cursor())
            .or_else(|| Self::first_interactive_index(&flat))
            .unwrap_or(0);
        let target_idx = Self::next_interactive_index(&flat, current_idx).unwrap_or(current_idx);
        self.nav
            .set_cursor_and_sync(flat[target_idx].clone(), &flat);
    }

    /// Moves the cursor one step up.
    pub fn move_up(&mut self) {
        let flat = self.flat_items();
        if flat.is_empty() {
            return;
        }
        let current_idx = flat
            .iter()
            .position(|c| c == self.nav.cursor())
            .or_else(|| Self::first_interactive_index(&flat))
            .unwrap_or(0);
        let target_idx = Self::prev_interactive_index(&flat, current_idx).unwrap_or(current_idx);
        self.nav
            .set_cursor_and_sync(flat[target_idx].clone(), &flat);
    }

    /// Moves the cursor to the first item.
    pub fn move_home(&mut self) {
        let flat = self.flat_items();
        if let Some(idx) = Self::first_interactive_index(&flat) {
            self.nav.set_cursor_and_sync(flat[idx].clone(), &flat);
        }
    }

    /// Moves the cursor to the last item.
    pub fn move_end(&mut self) {
        let flat = self.flat_items();
        if let Some(idx) = Self::last_interactive_index(&flat) {
            self.nav.set_cursor_and_sync(flat[idx].clone(), &flat);
        }
    }

    /// Sets the visible height (called during render).
    pub fn set_visible_height(&mut self, h: usize) {
        self.nav.set_visible_height(h);
    }

    /// Moves the cursor forward by `visible_height` items.
    pub fn move_page_down(&mut self) {
        let flat = self.flat_items();
        self.nav.move_page_down(&flat);
        self.snap_cursor_to_interactive(&flat, true);
    }

    /// Moves the cursor backward by `visible_height` items.
    pub fn move_page_up(&mut self) {
        let flat = self.flat_items();
        self.nav.move_page_up(&flat);
        self.snap_cursor_to_interactive(&flat, false);
    }

    /// Scrolls the visible window up by one line without moving the selection cursor.
    pub fn scroll_view_up(&mut self) {
        let visible_height = self.nav.visible_height();
        if visible_height == 0 {
            return;
        }
        let flat = self.flat_items();
        let item_count = flat.len();
        let cursor = self.nav.cursor().clone();
        let Some(selected_idx) = flat.iter().position(|c| c == &cursor) else {
            return;
        };
        let max_offset = item_count.saturating_sub(visible_height);
        let current_offset = self.nav.list_state().offset().min(max_offset);
        let new_offset = current_offset.saturating_sub(1);
        *self.nav.list_state_mut().offset_mut() = new_offset;
        if selected_idx >= new_offset + visible_height {
            *self.nav.list_state_mut().offset_mut() = selected_idx + 1 - visible_height;
        }
    }

    /// Scrolls the visible window down by one line without moving the selection cursor.
    pub fn scroll_view_down(&mut self) {
        let visible_height = self.nav.visible_height();
        if visible_height == 0 {
            return;
        }
        let flat = self.flat_items();
        let item_count = flat.len();
        if item_count == 0 {
            return;
        }
        let cursor = self.nav.cursor().clone();
        let Some(selected_idx) = flat.iter().position(|c| c == &cursor) else {
            return;
        };
        let max_offset = item_count.saturating_sub(visible_height);
        let current_offset = self.nav.list_state().offset().min(max_offset);
        let new_offset = current_offset.saturating_add(1).min(max_offset);
        *self.nav.list_state_mut().offset_mut() = new_offset;
        if selected_idx < new_offset {
            *self.nav.list_state_mut().offset_mut() = selected_idx;
        }
    }

    /// Scrolls the visible window up by one page without moving the selection cursor.
    pub fn scroll_view_page_up(&mut self) {
        let visible_height = self.nav.visible_height();
        if visible_height == 0 {
            return;
        }
        let flat = self.flat_items();
        let item_count = flat.len();
        let cursor = self.nav.cursor().clone();
        let Some(selected_idx) = flat.iter().position(|c| c == &cursor) else {
            return;
        };
        let max_offset = item_count.saturating_sub(visible_height);
        let current_offset = self.nav.list_state().offset().min(max_offset);
        let new_offset = current_offset.saturating_sub(visible_height);
        *self.nav.list_state_mut().offset_mut() = new_offset;
        if selected_idx >= new_offset + visible_height {
            *self.nav.list_state_mut().offset_mut() = selected_idx + 1 - visible_height;
        }
    }

    /// Scrolls the visible window down by one page without moving the selection cursor.
    pub fn scroll_view_page_down(&mut self) {
        let visible_height = self.nav.visible_height();
        if visible_height == 0 {
            return;
        }
        let flat = self.flat_items();
        let item_count = flat.len();
        if item_count == 0 {
            return;
        }
        let cursor = self.nav.cursor().clone();
        let Some(selected_idx) = flat.iter().position(|c| c == &cursor) else {
            return;
        };
        let max_offset = item_count.saturating_sub(visible_height);
        let current_offset = self.nav.list_state().offset().min(max_offset);
        let new_offset = current_offset
            .saturating_add(visible_height)
            .min(max_offset);
        *self.nav.list_state_mut().offset_mut() = new_offset;
        if selected_idx < new_offset {
            *self.nav.list_state_mut().offset_mut() = selected_idx;
        }
    }

    /// Centers the selected row in the visible window when possible.
    pub fn center_view_on_selection(&mut self) {
        let visible_height = self.nav.visible_height();
        if visible_height == 0 {
            return;
        }
        let flat = self.flat_items();
        let item_count = flat.len();
        let cursor = self.nav.cursor().clone();
        let Some(selected_idx) = flat.iter().position(|c| c == &cursor) else {
            return;
        };
        let max_offset = item_count.saturating_sub(visible_height);
        let center_row = visible_height / 2;
        let centered_offset = selected_idx.saturating_sub(center_row).min(max_offset);
        *self.nav.list_state_mut().offset_mut() = centered_offset;
    }

    #[cfg(test)]
    pub fn list_state_offset_for_test(&self) -> usize {
        self.nav.list_state().offset()
    }

    #[cfg(test)]
    pub fn set_list_state_offset_for_test(&mut self, offset: usize) {
        *self.nav.list_state_mut().offset_mut() = offset;
    }

    // === flat_items() ===

    /// Flattened ordered list of cursors matching the rendered list items.
    ///
    /// Memoized behind `(expansion.generation(), frame_epoch)`: the underlying
    /// [`walk_tree`] runs at most once per distinct state, so the 2–3 walks a
    /// single event used to trigger collapse to one. The returned vector is a
    /// clone of the cached list — byte-identical to the un-memoized output.
    pub(crate) fn flat_items(&self) -> Vec<RenderCursor> {
        self.ensure_flat_cache();
        self.flat_cache
            .borrow()
            .as_ref()
            .expect("cache populated by ensure_flat_cache")
            .cursors
            .clone()
    }

    /// The per-row [`CursorNodeInfo`] vector, index-aligned with [`flat_items`].
    ///
    /// Shares the single memoized walk with [`flat_items`]; Task 5.2 indexes it
    /// to resolve `selected_*` in O(1).
    #[allow(dead_code)]
    pub(crate) fn flat_node_infos(&self) -> Vec<CursorNodeInfo> {
        self.ensure_flat_cache();
        self.flat_cache
            .borrow()
            .as_ref()
            .expect("cache populated by ensure_flat_cache")
            .infos
            .clone()
    }

    /// The current memo key: the summed registry generation and the frame epoch.
    fn flat_cache_key(&self) -> (u64, u64) {
        (self.expansion.generation(), self.frame_epoch)
    }

    /// Recomputes the memoized flat list + node-info vector when the generation
    /// key has changed since the last computation; otherwise a no-op.
    fn ensure_flat_cache(&self) {
        let key = self.flat_cache_key();
        if self.flat_cache.borrow().as_ref().map(|c| c.key) == Some(key) {
            return;
        }
        let (cursors, infos) = self.compute_flat();
        #[cfg(test)]
        self.walk_count.set(self.walk_count.get() + 1);
        *self.flat_cache.borrow_mut() = Some(FlatCache {
            key,
            cursors,
            infos,
        });
    }

    /// Runs the unified [`walk_tree`] over each expanded frame ONCE, mapping
    /// every visited node to both a [`RenderCursor`] and an aligned
    /// [`CursorNodeInfo`] via [`FlatCollector`]. Collapsed frames carry no
    /// subtree, so the bare `Frame` row is emitted by visiting a collapsed frame
    /// node directly.
    fn compute_flat(&self) -> (Vec<RenderCursor>, Vec<CursorNodeInfo>) {
        // The cursor consumer never reads `object_phases`, and Live mode
        // resolves phases from `expansion_phases`; an empty map keeps the
        // output identical while satisfying `TreeData`.
        let object_phases = HashMap::new();
        let data = TreeData {
            object_fields: self.expansion.object_fields.as_map(),
            object_static_fields: self.expansion.object_static_fields.as_map(),
            collection_chunks: self.expansion.collection_chunks.as_map(),
            object_errors: self.expansion.object_errors.as_map(),
            object_phases: &object_phases,
        };
        let mut collector = FlatCollector::new();
        for frame in &self.frames {
            if self.expanded.contains(&frame.frame_id) {
                let empty = vec![];
                let vars = self.vars.get(&frame.frame_id).unwrap_or(&empty);
                let mode = WalkMode::Live {
                    expansion_phases: self.expansion.expansion_phases.as_map(),
                    static_section_expanded: self.expansion.static_section_expanded.as_set(),
                };
                let root = TreeRoot::Frame {
                    vars,
                    frame_id: frame.frame_id,
                };
                walk_tree(root, &data, mode, &mut collector);
            } else {
                collector.visit(&collapsed_frame_node(frame.frame_id));
            }
        }
        let (mut cursors, mut infos) = collector.into_parts();
        if cursors.is_empty() {
            cursors.push(RenderCursor::NoFrames);
            infos.push(CursorNodeInfo::no_frames());
        }
        (cursors, infos)
    }

    /// Number of real flat-list recomputations (cache misses). Test-only oracle
    /// for the memoization: two `flat_items` calls with no intervening mutation
    /// must increment it by exactly one.
    #[cfg(test)]
    pub(crate) fn debug_walk_count(&self) -> u64 {
        self.walk_count.get()
    }

    // === Rendering ===

    /// Builds the list items for rendering.
    pub fn build_items(&self) -> Vec<ListItem<'static>> {
        self.build_items_with_object_ids(false)
    }

    /// Builds list items with optional object ID display.
    pub fn build_items_with_object_ids(&self, show_object_ids: bool) -> Vec<ListItem<'static>> {
        use super::super::tree_render::{RenderOptions, TreeRoot, render_variable_tree};
        let mut items = Vec::new();
        for frame in &self.frames {
            let label = format_frame_label(frame);
            let is_expanded = self.expanded.contains(&frame.frame_id);
            let toggle = if !frame.has_variables {
                "  "
            } else if is_expanded {
                "- "
            } else {
                "+ "
            };
            let text = format!("{toggle}{label}");
            items.push(ListItem::new(Line::from(text)));

            if is_expanded {
                let empty = vec![];
                let vars = self.vars.get(&frame.frame_id).unwrap_or(&empty);
                let derived_phases = self.expansion.derive_object_phases();
                let tree_items = render_variable_tree(
                    TreeRoot::Frame {
                        vars,
                        frame_id: frame.frame_id,
                    },
                    self.expansion.object_fields.as_map(),
                    self.expansion.object_static_fields.as_map(),
                    self.expansion.collection_chunks.as_map(),
                    &derived_phases,
                    self.expansion.object_errors.as_map(),
                    RenderOptions {
                        show_object_ids,
                        snapshot_mode: false,
                        show_hidden: false,
                    },
                    None,
                    Some(self.expansion.expansion_phases.as_map()),
                    None,
                    Some(self.expansion.static_section_expanded.as_set()),
                );
                items.extend(tree_items);
            }
        }
        if items.is_empty() {
            items.push(ListItem::new(Line::from(Span::styled(
                "(no frames)",
                THEME.null_value,
            ))));
        }
        items
    }
}

/// The bare `Frame` node emitted for a collapsed frame, which carries no
/// subtree. Mapped by [`CursorCollector`] to `RenderCursor::At(frame_path)`.
fn collapsed_frame_node<'a>(frame_id: u64) -> TreeNode<'a> {
    TreeNode {
        path: NavigationPathBuilder::frame_only(FrameId(frame_id)),
        depth: 1,
        kind: NodeKind::Frame {
            frame_id,
            expanded: false,
        },
        phase: ExpansionPhase::Collapsed,
        object_id: None,
        hidden: false,
    }
}

#[cfg(test)]
mod memo_tests {
    use super::*;
    use crate::views::stack_view::VarIdx;
    use hprof_engine::{FrameInfo, LineNumber, VariableInfo, VariableValue};

    fn a_frame(frame_id: u64) -> FrameInfo {
        FrameInfo {
            frame_id,
            method_name: format!("m{frame_id}"),
            class_name: format!("C{frame_id}"),
            source_file: format!("C{frame_id}.java"),
            line: LineNumber::Line(1),
            has_variables: true,
        }
    }

    fn an_object_var(index: usize, object_id: u64) -> VariableInfo {
        VariableInfo {
            index,
            value: VariableValue::ObjectRef {
                id: object_id,
                class_name: "Object".to_string(),
                entry_count: None,
            },
        }
    }

    /// An expanded frame with one object-ref var — a non-trivial walk.
    fn expanded_state() -> StackState {
        let mut state = StackState::new(vec![a_frame(1)]);
        state.toggle_expand(1, vec![an_object_var(0, 100)]);
        state
    }

    #[test]
    fn flat_items_walks_once_without_mutation() {
        let mut state = expanded_state();
        // Invalidate the cache warmed during setup so the pair below starts
        // cold; the first call must walk, the second must hit the memo.
        state.set_expansion_loading(&NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build());
        let n0 = state.debug_walk_count();
        let _ = state.flat_items();
        let _ = state.flat_items();
        assert_eq!(
            state.debug_walk_count() - n0,
            1,
            "memoized: exactly one walk across two mutation-free calls"
        );
    }

    #[test]
    fn cursor_move_does_not_rewalk() {
        let mut state = expanded_state();
        let _ = state.flat_items();
        let after_first = state.debug_walk_count();
        state.move_down();
        state.move_up();
        let _ = state.flat_items();
        assert_eq!(
            state.debug_walk_count(),
            after_first,
            "cursor-only moves must not bump the generation nor rewalk"
        );
    }

    #[test]
    fn registry_mutation_invalidates_memo() {
        let mut state = expanded_state();
        let _ = state.flat_items();
        let before = state.debug_walk_count();
        state.set_expansion_done_at_path(
            &NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build(),
            100,
            Vec::new(),
        );
        let _ = state.flat_items();
        assert!(
            state.debug_walk_count() > before,
            "a registry mutation must invalidate the memo (fresh walk)"
        );
    }

    #[test]
    fn node_infos_align_with_flat_items() {
        let state = expanded_state();
        let cursors = state.flat_items();
        let infos = state.flat_node_infos();
        assert_eq!(
            cursors.len(),
            infos.len(),
            "flat_items and node infos must be index-aligned (same length)"
        );
        assert!(!infos.is_empty());
    }
}
