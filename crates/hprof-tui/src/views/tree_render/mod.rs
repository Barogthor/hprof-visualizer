//! Shared variable-tree rendering for [`StackView`] and
//! [`FavoritesPanel`].
//!
//! [`render_variable_tree`] produces a flat `Vec<ListItem>` from
//! a tree root without embedding cursor-selection styling — callers
//! apply selection via ratatui's `List::highlight_style` +
//! `ListState`.

mod collection;
mod expansion;
pub(crate) mod helpers;
mod variable;

use std::collections::{HashMap, HashSet};

use hprof_engine::{FieldInfo, VariableInfo};
use ratatui::{
    text::{Line, Span},
    widgets::ListItem,
};

use crate::favorites::HideKey;
use crate::theme::THEME;

use super::stack_view::{
    CollectionChunks, ExpansionPhase, FrameId, NavigationPath, NavigationPathBuilder, VarIdx,
};
use collection::append_collection_items;
use expansion::append_fields_expanded;
use variable::append_var;

/// Maximum `NavigationPath` segment count before a traversal
/// truncates. Shared by all three tree walkers (cursor in
/// `stack_view::state`, render here, and favorites metadata in
/// `favorites_panel`) so their row counts agree on deep trees.
pub(crate) const MAX_PATH_SEGMENTS: usize = 18;

/// Root of a variable tree to render.
pub(crate) enum TreeRoot<'a> {
    /// Render all variables of a stack frame.
    Frame {
        vars: &'a [VariableInfo],
        frame_id: u64,
    },
    /// Render the expanded fields of a single object.
    Subtree { root_id: u64 },
}

/// Rendering options that vary per panel.
pub(crate) struct RenderOptions {
    /// Whether object IDs should be shown in rendered labels.
    pub show_object_ids: bool,
    /// Whether rows without captured snapshot descendants should
    /// be marked as unavailable (`?`) instead of collapsed (`+`).
    pub snapshot_mode: bool,
    /// When `true`, hidden rows are rendered as
    /// `▪ [hidden: …]` placeholders so the user can navigate to
    /// them and restore individually.
    /// When `false` (default), hidden rows are absent from output.
    pub show_hidden: bool,
}

/// Shared read-only context threaded through all render helpers.
pub(super) struct RenderCtx<'a> {
    object_fields: &'a HashMap<u64, Vec<FieldInfo>>,
    object_static_fields: &'a HashMap<u64, Vec<FieldInfo>>,
    collection_chunks: &'a HashMap<u64, CollectionChunks>,
    object_phases: &'a HashMap<u64, ExpansionPhase>,
    object_errors: &'a HashMap<u64, String>,
    /// Path-keyed phases for live stack view mode.
    /// `None` in snapshot mode (favorites panel).
    expansion_phases: Option<&'a HashMap<NavigationPath, ExpansionPhase>>,
    /// Path-keyed collapsed set for favorites snapshot mode.
    /// `None` in live stack view mode.
    local_collapsed: Option<&'a HashSet<NavigationPath>>,
    show_object_ids: bool,
    snapshot_mode: bool,
    /// Row-level hide overlay — `None` means hiding not applicable.
    hidden_fields: Option<&'a HashSet<HideKey>>,
    /// Mirrors `RenderOptions::show_hidden`.
    show_hidden: bool,
    /// Tracks which `[static fields]` sections are expanded.
    /// `None` → treat as all collapsed (snapshot/favorites mode).
    static_section_expanded: Option<&'a HashSet<NavigationPath>>,
}

impl<'a> RenderCtx<'a> {
    /// Returns the expansion phase for a node.
    ///
    /// Branch priority:
    /// 1. Live mode (expansion_phases + path) → path-based lookup
    /// 2. Snapshot collapse (local_collapsed + path) → path in set?
    ///    Collapsed : data-present? Expanded : Collapsed
    /// 3. Snapshot collapse (local_collapsed + no path) → object_phases
    ///    fallback for non-toggleable rows (sentinels, labels)
    /// 4. Otherwise → object_phases fallback (stack view / legacy)
    pub(super) fn phase_for(
        &self,
        object_id: u64,
        path: Option<&NavigationPath>,
    ) -> ExpansionPhase {
        // Branch 1: live mode path-based lookup.
        if let (Some(ep), Some(p)) = (&self.expansion_phases, path) {
            return ep.get(p).cloned().unwrap_or(ExpansionPhase::Collapsed);
        }
        // Branch 2: snapshot collapse with path.
        if let (Some(lc), Some(p)) = (&self.local_collapsed, path) {
            if lc.contains(p) {
                return ExpansionPhase::Collapsed;
            }
            return if self.has_snapshot_data(object_id) {
                ExpansionPhase::Expanded
            } else {
                ExpansionPhase::Collapsed
            };
        }
        // Branch 3 & 4: object_phases fallback.
        helpers::get_phase(object_id, self.object_phases)
    }

    /// Whether the `[static fields]` section at `path` is
    /// expanded. Returns `false` when `path` is `None` or
    /// `static_section_expanded` is `None` (snapshot/favorites).
    pub(super) fn is_static_section_expanded(&self, path: Option<&NavigationPath>) -> bool {
        match (self.static_section_expanded, path) {
            (Some(set), Some(p)) => set.contains(p),
            _ => false,
        }
    }

    fn has_snapshot_data(&self, object_id: u64) -> bool {
        self.object_fields.contains_key(&object_id)
            || self.object_static_fields.contains_key(&object_id)
            || self.collection_chunks.contains_key(&object_id)
    }
}

/// Renders a variable tree into a flat list of styled items.
///
/// No cursor is embedded — selection is handled by the caller via
/// `List::highlight_style` + `ListState`.
///
/// - `TreeRoot::Frame` produces the same item order as
///   `flat_items()`'s variable section, so `ListState` offsets
///   remain correct for `StackView`.
/// - `TreeRoot::Subtree` starts at indent `"  "` (two spaces)
///   for use in `FavoritesPanel`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_variable_tree(
    root: TreeRoot<'_>,
    object_fields: &HashMap<u64, Vec<FieldInfo>>,
    object_static_fields: &HashMap<u64, Vec<FieldInfo>>,
    collection_chunks: &HashMap<u64, CollectionChunks>,
    object_phases: &HashMap<u64, ExpansionPhase>,
    object_errors: &HashMap<u64, String>,
    options: RenderOptions,
    hidden_fields: Option<&HashSet<HideKey>>,
    expansion_phases: Option<&HashMap<NavigationPath, ExpansionPhase>>,
    local_collapsed: Option<&HashSet<NavigationPath>>,
    static_section_expanded: Option<&HashSet<NavigationPath>>,
) -> Vec<ListItem<'static>> {
    let ctx = RenderCtx {
        object_fields,
        object_static_fields,
        collection_chunks,
        object_phases,
        object_errors,
        expansion_phases,
        local_collapsed,
        show_object_ids: options.show_object_ids,
        snapshot_mode: options.snapshot_mode,
        hidden_fields,
        show_hidden: options.show_hidden,
        static_section_expanded,
    };
    let build_paths = expansion_phases.is_some() || local_collapsed.is_some();
    let mut items = Vec::new();
    match root {
        TreeRoot::Frame { vars, frame_id } => {
            if vars.is_empty() {
                items.push(ListItem::new(Line::from(Span::styled(
                    "  (no locals)",
                    THEME.null_value,
                ))));
            } else {
                for (var_idx, var) in vars.iter().enumerate() {
                    let key = HideKey::Var(var_idx);
                    let is_hidden = ctx.hidden_fields.map(|s| s.contains(&key)).unwrap_or(false);
                    if is_hidden {
                        if ctx.show_hidden {
                            items.push(ListItem::new(Line::from(Span::styled(
                                format!("  \u{25AA} [hidden: var[{}]]", var_idx),
                                THEME.null_value,
                            ))));
                        }
                        continue;
                    }
                    let path = if build_paths {
                        Some(NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx)).build())
                    } else {
                        None
                    };
                    append_var(var, "  ", &ctx, &mut items, path);
                }
            }
        }
        TreeRoot::Subtree { root_id } => {
            let subtree_path = if build_paths {
                Some(NavigationPathBuilder::new(FrameId(root_id), VarIdx(0)).build())
            } else {
                None
            };
            if let Some(chunks) = ctx.collection_chunks.get(&root_id) {
                append_collection_items(root_id, chunks, "  ", &ctx, &mut items, subtree_path);
            } else {
                let mut visited = HashSet::new();
                append_fields_expanded(
                    root_id,
                    "  ",
                    &ctx,
                    &mut visited,
                    &mut items,
                    false,
                    subtree_path,
                );
            }
        }
    }
    items
}

#[cfg(test)]
mod tests;
