//! Favorites panel widget: renders pinned snapshots side-by-side.
//!
//! [`FavoritesPanel`] is a [`StatefulWidget`] that renders each [`PinnedItem`]
//! with a header and its frozen variable tree via [`render_variable_tree`].

use std::collections::HashMap;

use hprof_engine::FieldInfo;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, List, ListItem, ListState, StatefulWidget, Widget},
};

use crate::{
    favorites::{HideKey, PinnedItem, PinnedSnapshot},
    theme::THEME,
    views::{
        stack_view::{CollectionChunks, ExpansionPhase, NavigationPath},
        tree_render::{RenderOptions, TreeRoot, render_variable_tree},
        tree_walk::{MetadataVisitor, TreeData, WalkMode, walk_tree},
    },
};

type RowKindMap = HashMap<usize, (u64, bool)>;
type ChunkSentinelMap = HashMap<usize, (u64, usize)>;
type FieldRowMap = HashMap<usize, (HideKey, bool)>;
type PathMap = Vec<Option<NavigationPath>>;
type RowMetadata = (usize, RowKindMap, ChunkSentinelMap, FieldRowMap, PathMap);

/// Render-time data for the favorites panel (non-mutable).
pub struct FavoritesPanel<'a> {
    /// Whether this panel has keyboard focus.
    pub focused: bool,
    /// Whether object IDs should be shown in rendered rows.
    pub show_object_ids: bool,
    /// Pinned items to display (borrowed from `App`).
    pub pinned: &'a [PinnedItem],
}

/// Mutable scroll state for the favorites panel.
#[derive(Default)]
pub struct FavoritesPanelState {
    /// Index of the selected pinned item (0..items_len).
    selected_item: usize,
    items_len: usize,
    /// Sub-row within the selected item (0 = header row).
    sub_row: usize,
    /// Total rendered rows per item.
    row_counts: Vec<usize>,
    /// Per-item row-kind map: sub_row -> (object_id, is_collapsed).
    row_kind_maps: Vec<RowKindMap>,
    /// Per-item chunk sentinel map: sub_row -> (collection_id, chunk_offset).
    chunk_sentinel_maps: Vec<ChunkSentinelMap>,
    /// Per-item field-row map: sub_row -> (HideKey, is_hidden).
    field_row_maps: Vec<FieldRowMap>,
    /// Per-item path map: sub_row -> NavigationPath for toggleable rows.
    path_maps: Vec<Vec<Option<NavigationPath>>>,
    /// ratatui list state — selected index is the absolute flat-row position.
    list_state: ListState,
}

impl FavoritesPanelState {
    /// Returns selected item index in `pinned`.
    pub fn selected_index(&self) -> usize {
        self.selected_item
    }

    /// Updates known item count for selection sync.
    pub fn set_items_len(&mut self, len: usize) {
        self.items_len = len;
        if len == 0 {
            self.selected_item = 0;
            self.sub_row = 0;
            self.row_counts.clear();
            self.row_kind_maps.clear();
            self.chunk_sentinel_maps.clear();
            self.field_row_maps.clear();
            self.path_maps.clear();
            self.list_state.select(None);
            return;
        }

        self.selected_item = self.selected_item.min(len.saturating_sub(1));
        self.row_counts.resize(len, 1);
        self.row_kind_maps.resize_with(len, HashMap::new);
        self.chunk_sentinel_maps.resize_with(len, HashMap::new);
        self.field_row_maps.resize_with(len, HashMap::new);
        self.path_maps.resize_with(len, Vec::new);
        self.clamp_sub_row();
    }

    /// Sets selected item index, or fully deselects when `None`.
    pub fn set_selected_index(&mut self, idx: Option<usize>) {
        if self.items_len == 0 {
            self.selected_item = 0;
            self.sub_row = 0;
            self.list_state.select(None);
            return;
        }

        match idx {
            Some(i) => {
                let clamped = i.min(self.items_len.saturating_sub(1));
                if clamped != self.selected_item {
                    self.selected_item = clamped;
                    self.sub_row = 0;
                }
                self.clamp_sub_row();
            }
            None => {
                self.selected_item = 0;
                self.sub_row = 0;
                self.list_state.select(None);
            }
        }
    }

    pub(crate) fn update_row_metadata(
        &mut self,
        row_counts: Vec<usize>,
        row_kind_maps: Vec<RowKindMap>,
        chunk_sentinel_maps: Vec<ChunkSentinelMap>,
        field_row_maps: Vec<FieldRowMap>,
        path_maps: Vec<PathMap>,
    ) {
        debug_assert_eq!(
            row_counts.len(),
            self.items_len,
            "row_counts length mismatch"
        );
        debug_assert_eq!(
            row_kind_maps.len(),
            self.items_len,
            "row_kind_maps length mismatch"
        );
        debug_assert_eq!(
            chunk_sentinel_maps.len(),
            self.items_len,
            "chunk_sentinel_maps length mismatch"
        );
        debug_assert_eq!(
            field_row_maps.len(),
            self.items_len,
            "field_row_maps length mismatch"
        );
        debug_assert_eq!(path_maps.len(), self.items_len, "path_maps length mismatch");

        self.row_counts = row_counts;
        self.row_kind_maps = row_kind_maps;
        self.chunk_sentinel_maps = chunk_sentinel_maps;
        self.field_row_maps = field_row_maps;
        self.path_maps = path_maps;
        self.clamp_sub_row();
    }

    /// Syncs the ratatui list-state selection to the current absolute row so
    /// the panel highlight tracks the cursor. Called from every nav/metadata
    /// mutator; the widget's `render` no longer touches selection (TUI-11).
    fn sync_list_selection(&mut self) {
        let sel = (self.items_len != 0).then(|| self.abs_row());
        self.list_state.select(sel);
    }

    pub fn move_up(&mut self) {
        if self.items_len == 0 {
            return;
        }
        if self.sub_row > 0 {
            self.sub_row -= 1;
        } else if self.selected_item > 0 {
            self.selected_item -= 1;
            self.sub_row = self
                .row_counts
                .get(self.selected_item)
                .copied()
                .unwrap_or(1)
                .saturating_sub(1);
        }
        self.sync_list_selection();
    }

    pub fn move_down(&mut self) {
        if self.items_len == 0 {
            return;
        }
        let rows = self
            .row_counts
            .get(self.selected_item)
            .copied()
            .unwrap_or(1);
        if self.sub_row + 1 < rows {
            self.sub_row += 1;
        } else if self.selected_item + 1 < self.items_len {
            self.selected_item += 1;
            self.sub_row = 0;
        }
        self.sync_list_selection();
    }

    pub fn list_state_mut(&mut self) -> &mut ListState {
        &mut self.list_state
    }

    pub fn abs_row(&self) -> usize {
        if self.items_len == 0 || self.selected_item >= self.row_counts.len() {
            return 0;
        }
        self.row_counts[..self.selected_item].iter().sum::<usize>() + self.sub_row
    }

    pub fn current_toggleable_object(&self) -> Option<(u64, bool)> {
        self.row_kind_maps
            .get(self.selected_item)?
            .get(&self.sub_row)
            .copied()
    }

    /// Returns the `NavigationPath` for the row under the cursor,
    /// or `None` if on a non-toggleable row (header/separator).
    pub fn current_toggleable_path(&self) -> Option<&NavigationPath> {
        self.path_maps
            .get(self.selected_item)?
            .get(self.sub_row)?
            .as_ref()
    }

    pub fn current_chunk_sentinel(&self) -> Option<(u64, usize)> {
        self.chunk_sentinel_maps
            .get(self.selected_item)?
            .get(&self.sub_row)
            .copied()
    }

    /// Returns the `HideKey` and hidden status for the row currently under the
    /// cursor, or `None` if the cursor is on the header or a non-hideable row.
    pub fn field_key_at_cursor(&self) -> Option<(HideKey, bool)> {
        self.field_row_maps
            .get(self.selected_item)?
            .get(&self.sub_row)
            .copied()
    }

    /// Jump to the previous pinned item's header row.
    pub fn jump_to_prev_pin(&mut self) {
        if self.selected_item > 0 {
            self.selected_item -= 1;
            self.sub_row = 0;
            self.clamp_sub_row();
        }
    }

    /// Jump to the next pinned item's header row.
    pub fn jump_to_next_pin(&mut self) {
        if self.selected_item + 1 < self.items_len {
            self.selected_item += 1;
            self.sub_row = 0;
            self.clamp_sub_row();
        }
    }

    pub(crate) fn clamp_sub_row(&mut self) {
        let max_sub_row = self
            .row_counts
            .get(self.selected_item)
            .copied()
            .unwrap_or(1)
            .saturating_sub(1);
        self.sub_row = self.sub_row.min(max_sub_row);
        self.sync_list_selection();
    }

    #[cfg(test)]
    pub(crate) fn row_counts_for_test(&self) -> &[usize] {
        &self.row_counts
    }
}

fn object_phases_for_item(
    object_fields: &HashMap<u64, Vec<FieldInfo>>,
    object_static_fields: &HashMap<u64, Vec<FieldInfo>>,
    collection_chunks: &HashMap<u64, CollectionChunks>,
) -> HashMap<u64, ExpansionPhase> {
    object_fields
        .keys()
        .chain(object_static_fields.keys())
        .chain(collection_chunks.keys())
        .map(|&id| (id, ExpansionPhase::Expanded))
        .collect()
}

/// Thin metadata builder over the unified [`walk_tree`] + [`MetadataVisitor`]
/// (TUI-04/05). Reproduces the header/truncated-prefix and trailing-separator
/// wrapping the legacy `MetadataCollector` caller applied, so its output stays
/// byte-for-byte identical to the pre-Phase-4 `collect_row_metadata`.
///
/// Still `pub(crate)` so the `tree_walk::metadata_visitor` golden oracle can
/// call it as the equality baseline.
pub(crate) fn collect_row_metadata(item: &PinnedItem) -> RowMetadata {
    match &item.snapshot {
        PinnedSnapshot::Frame {
            variables,
            object_fields,
            object_static_fields,
            collection_chunks,
            truncated,
        } => walked_snapshot_metadata(
            TreeRoot::Frame {
                vars: variables,
                frame_id: 0,
            },
            object_fields,
            object_static_fields,
            collection_chunks,
            item,
            *truncated,
        ),
        PinnedSnapshot::Subtree {
            root_id,
            object_fields,
            object_static_fields,
            collection_chunks,
            truncated,
        } => walked_snapshot_metadata(
            TreeRoot::Subtree { root_id: *root_id },
            object_fields,
            object_static_fields,
            collection_chunks,
            item,
            *truncated,
        ),
        // Header + one content row + separator, no maps.
        PinnedSnapshot::Primitive { .. } | PinnedSnapshot::UnexpandedRef { .. } => (
            3,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            vec![None, None, None],
        ),
    }
}

/// Walks a Frame/Subtree snapshot with [`MetadataVisitor`] and re-applies the
/// favorites-panel wrapping: a header row (plus an optional truncated-marker
/// row) reserved ahead of the walk via `start_count`, and a trailing separator
/// row. `path_map` is prefixed with `None` placeholders for the reserved rows
/// so `path_map[sub_row]` aligns with `kind_map[sub_row]`.
fn walked_snapshot_metadata(
    root: TreeRoot<'_>,
    object_fields: &HashMap<u64, Vec<FieldInfo>>,
    object_static_fields: &HashMap<u64, Vec<FieldInfo>>,
    collection_chunks: &HashMap<u64, CollectionChunks>,
    item: &PinnedItem,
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
        local_collapsed: &item.local_collapsed,
        hidden_fields: &item.hidden_fields,
        show_hidden: item.show_hidden,
    };
    let mut visitor = MetadataVisitor::new(&data, start_count);
    walk_tree(root, &data, mode, &mut visitor);
    let (rc, km, sm, fm, mut pm) = visitor.into_parts();
    let mut aligned = vec![None; start_count];
    aligned.append(&mut pm);
    aligned.push(None); // trailing separator row
    (rc + 1, km, sm, fm, aligned)
}

impl StatefulWidget for FavoritesPanel<'_> {
    type State = FavoritesPanelState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        // Row metadata and the list-state selection are computed on pin
        // MUTATION (`App::recompute_pin_metadata` + `FavoritesPanelState`'s
        // own nav methods), never here: a render-time recompute left input
        // handlers reading one-frame-stale `row_counts` (TUI-11). This body
        // is now presentation-only.
        let border_style = if self.focused {
            THEME.border_focused
        } else {
            THEME.border_unfocused
        };
        let title = format!("Favorites [{}]", self.pinned.len());
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Plain)
            .border_style(border_style)
            .title(title)
            .title_bottom(Line::from(Span::raw("[f] unpin")));
        let inner = block.inner(area);
        block.render(area, buf);

        let mut items: Vec<ListItem<'static>> = Vec::new();

        for item in self.pinned {
            let header_text = match &item.snapshot {
                PinnedSnapshot::Frame { .. } => {
                    format!("[F] {} · {}", item.thread_name, item.frame_label)
                }
                _ => format!(
                    "[V] {} · {} › {}",
                    item.thread_name, item.frame_label, item.item_label
                ),
            };
            items.push(ListItem::new(Line::from(Span::styled(
                header_text,
                THEME.status_bar_bg,
            ))));

            match &item.snapshot {
                PinnedSnapshot::Frame {
                    variables,
                    object_fields,
                    object_static_fields,
                    collection_chunks,
                    truncated,
                } => {
                    if *truncated {
                        items.push(ListItem::new(Line::from(Span::styled(
                            "  [!] snapshot partiel — trop d'objets",
                            THEME.error_indicator,
                        ))));
                    }
                    let object_phases = object_phases_for_item(
                        object_fields,
                        object_static_fields,
                        collection_chunks,
                    );
                    let tree = render_variable_tree(
                        TreeRoot::Frame {
                            vars: variables,
                            frame_id: 0,
                        },
                        object_fields,
                        object_static_fields,
                        collection_chunks,
                        &object_phases,
                        &HashMap::new(),
                        RenderOptions {
                            show_object_ids: self.show_object_ids,
                            snapshot_mode: true,
                            show_hidden: item.show_hidden,
                        },
                        Some(&item.hidden_fields),
                        None,
                        Some(&item.local_collapsed),
                        None,
                    );
                    items.extend(tree);
                }
                PinnedSnapshot::Subtree {
                    root_id,
                    object_fields,
                    object_static_fields,
                    collection_chunks,
                    truncated,
                } => {
                    if *truncated {
                        items.push(ListItem::new(Line::from(Span::styled(
                            "  [!] snapshot partiel — trop d'objets",
                            THEME.error_indicator,
                        ))));
                    }
                    let object_phases = object_phases_for_item(
                        object_fields,
                        object_static_fields,
                        collection_chunks,
                    );
                    let tree = render_variable_tree(
                        TreeRoot::Subtree { root_id: *root_id },
                        object_fields,
                        object_static_fields,
                        collection_chunks,
                        &object_phases,
                        &HashMap::new(),
                        RenderOptions {
                            show_object_ids: self.show_object_ids,
                            snapshot_mode: true,
                            show_hidden: item.show_hidden,
                        },
                        Some(&item.hidden_fields),
                        None,
                        Some(&item.local_collapsed),
                        None,
                    );
                    items.extend(tree);
                }
                PinnedSnapshot::UnexpandedRef {
                    class_name,
                    object_id,
                } => {
                    let short = class_name.rsplit('.').next().unwrap_or(class_name);
                    let label = if *object_id == 0 {
                        format!("  {short} [not expanded]")
                    } else {
                        format!("  {short} @ 0x{object_id:X} [not expanded]")
                    };
                    items.push(ListItem::new(Line::from(Span::raw(label))));
                }
                PinnedSnapshot::Primitive { value_label } => {
                    items.push(ListItem::new(Line::from(Span::raw(format!(
                        "  {value_label}"
                    )))));
                }
            }

            items.push(ListItem::new(Line::from("")));
        }

        if items.is_empty() {
            items.push(ListItem::new(Line::from(Span::styled(
                "(no favorites)",
                THEME.null_value,
            ))));
        }

        let list = List::new(items).highlight_style(THEME.selection_bg);
        StatefulWidget::render(list, inner, buf, state.list_state_mut());
    }
}

#[cfg(test)]
mod tests;
