//! Shared variable-tree rendering for [`StackView`] and
//! [`FavoritesPanel`].
//!
//! [`render_variable_tree`] produces a flat `Vec<ListItem>` from
//! a tree root without embedding cursor-selection styling — callers
//! apply selection via ratatui's `List::highlight_style` +
//! `ListState`.

pub(crate) mod helpers;

use std::collections::{HashMap, HashSet};

use hprof_engine::{FieldInfo, VariableInfo};
use ratatui::widgets::ListItem;

use crate::favorites::HideKey;

use super::stack_view::{CollectionChunks, ExpansionPhase, NavigationPath};
use super::tree_walk::{ItemRenderer, TreeData, WalkMode, walk_tree};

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

/// Renders a variable tree into a flat list of styled items.
///
/// A thin adapter over the unified [`walk_tree`] traversal: it builds a
/// [`TreeData`] + the matching [`WalkMode`] from the panel-specific arguments,
/// then maps each visited node through [`ItemRenderer`]. No cursor is embedded —
/// selection is handled by the caller via `List::highlight_style` + `ListState`.
///
/// Mode selection mirrors the legacy `RenderCtx::phase_for` branch priority:
/// `expansion_phases` present → [`WalkMode::Live`]; else `local_collapsed`
/// present → [`WalkMode::Snapshot`]; else the object-id-keyed
/// [`WalkMode::Derived`] regime.
///
/// - `TreeRoot::Frame` produces the same item order as `flat_items()`'s
///   variable section — the leading `Frame` header row the walker emits is
///   dropped here, since the stack widget renders that header itself — so
///   `ListState` offsets remain correct for `StackView`.
/// - `TreeRoot::Subtree` starts at indent `"  "` (two spaces) for use in
///   `FavoritesPanel`.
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
    let data = TreeData {
        object_fields,
        object_static_fields,
        collection_chunks,
        object_errors,
        object_phases,
    };
    let empty_hidden = HashSet::new();
    let empty_sections = HashSet::new();
    let show_hidden = options.show_hidden;
    let snapshot_mode = options.snapshot_mode;
    let mode = if let Some(expansion_phases) = expansion_phases {
        WalkMode::Live {
            expansion_phases,
            static_section_expanded: static_section_expanded.unwrap_or(&empty_sections),
        }
    } else if let Some(local_collapsed) = local_collapsed {
        WalkMode::Snapshot {
            local_collapsed,
            hidden_fields: hidden_fields.unwrap_or(&empty_hidden),
            show_hidden,
        }
    } else {
        WalkMode::Derived {
            hidden_fields: hidden_fields.unwrap_or(&empty_hidden),
            show_hidden,
            snapshot_mode,
        }
    };
    let is_frame = matches!(&root, TreeRoot::Frame { .. });
    let mut renderer = if is_frame {
        ItemRenderer::new(options, &data)
    } else {
        ItemRenderer::new_subtree(options, &data)
    };
    walk_tree(root, &data, mode, &mut renderer);
    let mut items = renderer.into_items();
    // The walker emits a `Frame` header row first for `TreeRoot::Frame`; the
    // stack widget renders that header itself, so it is dropped here to keep
    // `render_variable_tree`'s output byte-identical to the legacy walkers.
    if is_frame && !items.is_empty() {
        items.remove(0);
    }
    items
}

#[cfg(test)]
mod tests;
