//! [`ItemRenderer`] — the render consumer of [`walk_tree`](super::walk_tree).
//!
//! Maps each visited [`TreeNode`] to exactly one styled [`ratatui::widgets::ListItem`],
//! reusing the existing pure formatting helpers from `tree_render`
//! (`push_field_row`, `format_failed_label`) and `stack_view::format`
//! (`format_object_ref_collapsed`, `format_field_value_display`,
//! `field_value_style`, `format_entry_value_text`, `StackState::format_entry_line`)
//! rather than reinventing styles or strings. It is the SECOND [`TreeVisitor`]
//! wired onto the unified walker (TUI-04/05), after
//! [`CursorCollector`](super::CursorCollector).
//!
//! Scope: Live (`TreeRoot::Frame`) and Snapshot / Derived (`TreeRoot::Frame` /
//! `TreeRoot::Subtree`) modes. Task 3.2a closed the `NodeKind::Cyclic` payload
//! gap (the node now carries the referencing field + parent object id, so the
//! exact `↻` marker is rendered without re-derivation) and added the Subtree
//! synthetic-root indent offset plus the `▪ [hidden: …]` overlay. Task 3.2b
//! made `render_variable_tree` an adapter over this visitor and ported the
//! Snapshot-only `unavailable` (`?`) row — an object ref with no captured data,
//! resolved via [`TreeData::object_phases`] exactly as the old
//! `object_ref_state` did. The `NodeKind::Frame` header row it emits is dropped
//! by the adapter (the stack widget renders that header itself), so its
//! placeholder label text is outside the byte-identical oracle scope.

use ratatui::{
    style::Style,
    text::{Line, Span},
    widgets::ListItem,
};

use hprof_engine::{EntryInfo, FieldInfo, FieldValue, VariableInfo, VariableValue};

use crate::app::cursor_command::ChunkKind;
use crate::theme::THEME;
use crate::views::stack_view::{
    ExpansionPhase, NavigationPath, PathSegment, StackState, field_value_style,
    format_entry_value_text, format_field_value_display, format_object_ref_collapsed,
};
use crate::views::tree_render::RenderOptions;
use crate::views::tree_render::helpers::{format_failed_label, push_field_row};

use super::{NodeKind, TreeData, TreeNode, TreeVisitor};

/// Accumulates one styled [`ListItem`] per visited node, in traversal order.
///
/// Reads [`TreeData`] only for information the visited node itself doesn't
/// carry: the `[static fields]` header's total count
/// (`object_static_fields`) and Failed-phase error messages
/// (`object_errors`).
pub(crate) struct ItemRenderer<'a> {
    items: Vec<ListItem<'static>>,
    opts: RenderOptions,
    data: &'a TreeData<'a>,
    /// Extra indent levels subtracted from every row's `depth`. `0` for a
    /// `TreeRoot::Frame` walk (the depth-2 `Var` row is emitted); `1` for a
    /// `TreeRoot::Subtree` walk, whose depth-2 synthetic root gets no row of
    /// its own, so its fields sit one level shallower than their raw depth.
    depth_offset: usize,
}

impl<'a> ItemRenderer<'a> {
    /// Creates a renderer for a [`TreeRoot::Frame`](super::TreeRoot) walk.
    pub(crate) fn new(opts: RenderOptions, data: &'a TreeData<'a>) -> Self {
        Self {
            items: Vec::new(),
            opts,
            data,
            depth_offset: 0,
        }
    }

    /// Creates a renderer for a [`TreeRoot::Subtree`](super::TreeRoot) walk,
    /// whose synthetic root object is expanded in place with no row of its own.
    pub(crate) fn new_subtree(opts: RenderOptions, data: &'a TreeData<'a>) -> Self {
        Self {
            items: Vec::new(),
            opts,
            data,
            depth_offset: 1,
        }
    }

    /// Consumes the renderer, returning the accumulated items.
    pub(crate) fn into_items(self) -> Vec<ListItem<'static>> {
        self.items
    }

    /// Computes the exact `"  "`-unit indent the legacy `append_*` functions
    /// build for `node`: `depth - 1 - depth_offset` base levels plus the
    /// per-kind and static-section bumps. See the task report for the
    /// empirical derivation (traced against `render_variable_tree`).
    fn indent(&self, node: &TreeNode<'_>) -> String {
        let bump = own_bump(&node.kind) + usize::from(in_static_section(&node.path));
        let base = node.depth.saturating_sub(1 + self.depth_offset);
        "  ".repeat(base + bump)
    }

    /// Whether an object-ref renders as `unavailable` (`?`): a Snapshot-mode
    /// ref whose target has no captured data. Ports `object_ref_state`
    /// (`tree_render::helpers`) verbatim — empty collections and loaded
    /// collections are never unavailable, and `object_phases` participates in
    /// the `has_snapshot_data` test exactly as the legacy predicate did.
    fn is_unavailable(&self, id: u64, entry_count: Option<u64>) -> bool {
        if !self.opts.snapshot_mode || entry_count == Some(0) {
            return false;
        }
        if entry_count.is_some() && self.data.collection_chunks.contains_key(&id) {
            return false;
        }
        let has_snapshot_data = self.data.object_fields.contains_key(&id)
            || self.data.object_static_fields.contains_key(&id)
            || self.data.object_phases.contains_key(&id);
        !has_snapshot_data
    }
}

/// Whether `path` descends from an expanded `[static fields]` section: every
/// row inside one renders one extra `"  "` deeper than its raw path depth
/// would otherwise suggest, because the old string-threaded indent grew an
/// extra level entering the static section that `NavigationPath` never
/// encoded as its own segment (static contexts never nest, so this is a
/// simple presence check, not a count).
fn in_static_section(path: &NavigationPath) -> bool {
    path.segments()
        .iter()
        .any(|s| matches!(s, PathSegment::StaticField(_)))
}

/// Per-`NodeKind` extra `"  "` units on top of `depth - 1`, for the kinds
/// hand-formatted directly (no separate toggle span) at their *parent's*
/// unchanged path — one level deeper than that raw depth alone implies.
/// `Cyclic` is `0`: it is emitted at the field-extended child path (like a
/// `Field`), so its depth already accounts for the level. `Overflow` sits as a
/// sibling of the static field rows (one level past its own header), hence `2`.
fn own_bump(kind: &NodeKind<'_>) -> usize {
    match kind {
        NodeKind::StaticHeader | NodeKind::Loading => 1,
        NodeKind::Overflow { .. } => 2,
        _ => 0,
    }
}

/// Suppresses the toggle for empty collections (`entry_count == Some(0)`),
/// mirroring `object_ref_state`'s early return. The Snapshot-only `?`
/// (`unavailable`) row is handled ahead of this by [`ItemRenderer::is_unavailable`].
fn effective_phase(entry_count: Option<u64>, phase: &ExpansionPhase) -> Option<ExpansionPhase> {
    if entry_count == Some(0) {
        None
    } else {
        Some(phase.clone())
    }
}

/// Toggle glyph for a resolved (already-`Some(0)`-adjusted) phase. Shared by
/// `Var`, `Field`/`Static`, and `Entry` — the same mapping `append_var` and
/// `render_single_field` both use.
fn expand_toggle(phase: &Option<ExpansionPhase>) -> &'static str {
    match phase {
        None => "  ",
        Some(ExpansionPhase::Failed) => "! ",
        Some(ExpansionPhase::Collapsed) => "+ ",
        Some(ExpansionPhase::Expanded) | Some(ExpansionPhase::Loading) => "- ",
    }
}

impl TreeVisitor for ItemRenderer<'_> {
    fn visit(&mut self, node: &TreeNode<'_>) {
        if node.hidden {
            self.visit_hidden(node);
            return;
        }
        self.dispatch(node);
    }
}

impl ItemRenderer<'_> {
    fn dispatch(&mut self, node: &TreeNode<'_>) {
        let ind = self.indent(node);
        match &node.kind {
            NodeKind::Frame { frame_id, expanded } => self.visit_frame(*frame_id, *expanded, &ind),
            NodeKind::Var(var, idx) => self.visit_var(var, *idx, &node.phase, &ind),
            NodeKind::Field(field, ..) => self.visit_field_row(field, &node.phase, &ind),
            NodeKind::Static(field, _) => self.visit_field_row(field, &node.phase, &ind),
            NodeKind::StaticHeader => self.visit_static_header(node, &ind),
            NodeKind::Entry(entry) => self.visit_entry(entry, &node.phase, &ind),
            NodeKind::ChunkHeader {
                offset,
                limit,
                state,
            } => self.visit_chunk_header(*offset, *limit, state, &ind),
            NodeKind::NoFields => self.push_plain(&ind, "(no fields)", THEME.null_value),
            NodeKind::Cyclic {
                field,
                parent_object_id,
                ..
            } => self.visit_cyclic(field, *parent_object_id, &ind),
            NodeKind::Loading => self.push_plain(&ind, "~ Loading...", THEME.loading_indicator),
            NodeKind::Overflow { hidden } => {
                let text = format!("[+{hidden} more static fields]");
                self.push_plain(&ind, &text, THEME.null_value);
            }
            NodeKind::NoLocals => self.push_plain(&ind, "(no locals)", THEME.null_value),
            NodeKind::NoFrames => self.push_plain("", "(no frames)", THEME.null_value),
        }
    }

    fn push_plain(&mut self, indent: &str, text: &str, style: Style) {
        self.items.push(ListItem::new(Line::from(Span::styled(
            format!("{indent}{text}"),
            style,
        ))));
    }

    /// Best-effort placeholder — see the module doc comment. `NodeKind::Frame`
    /// carries only `frame_id`/`expanded`, not the `FrameInfo` label text
    /// (`format_frame_label`), which `render_variable_tree` never renders
    /// either (out of this task's byte-identical oracle scope).
    fn visit_frame(&mut self, frame_id: u64, expanded: bool, indent: &str) {
        let toggle = if expanded { "- " } else { "+ " };
        let text = format!("{indent}{toggle}frame#{frame_id}");
        self.items.push(ListItem::new(Line::from(text)));
    }

    /// Ports `append_var`'s row (local variable, `null`, or object-ref with
    /// its always-`format_object_ref_collapsed` label).
    fn visit_var(&mut self, var: &VariableInfo, idx: usize, phase: &ExpansionPhase, indent: &str) {
        let VariableValue::ObjectRef {
            id,
            class_name,
            entry_count,
        } = &var.value
        else {
            push_field_row(
                &mut self.items,
                indent,
                "  ",
                format!("[{idx}] null"),
                Style::new(),
            );
            return;
        };
        if self.is_unavailable(*id, *entry_count) {
            let label = format_object_ref_collapsed(
                class_name,
                *entry_count,
                self.opts.show_object_ids,
                *id,
            );
            push_field_row(
                &mut self.items,
                indent,
                "? ",
                format!("[{idx}] local variable: {label}"),
                THEME.null_value,
            );
            return;
        }
        let eff = effective_phase(*entry_count, phase);
        let toggle = expand_toggle(&eff);
        // Failed uses the bare failed label (no "local variable: " prefix);
        // every other branch wraps `format_object_ref_collapsed` with it —
        // ports `append_var`'s asymmetric `val_str` construction exactly.
        let (style, label) = if matches!(eff, Some(ExpansionPhase::Failed)) {
            let err = self
                .data
                .object_errors
                .get(id)
                .map(String::as_str)
                .unwrap_or("Failed to resolve object");
            (
                THEME.error_indicator,
                format!("[{idx}] {}", format_failed_label(class_name, err)),
            )
        } else {
            let style = if matches!(eff, Some(ExpansionPhase::Loading)) {
                THEME.loading_indicator
            } else {
                Style::new()
            };
            let inner = format_object_ref_collapsed(
                class_name,
                *entry_count,
                self.opts.show_object_ids,
                *id,
            );
            (style, format!("[{idx}] local variable: {inner}"))
        };
        push_field_row(&mut self.items, indent, toggle, label, style);
    }

    /// Ports `render_single_field`'s formatting core. The Snapshot-only `?`
    /// (`unavailable`) row is drawn ahead of this by the `is_unavailable` guard.
    fn visit_field_row(&mut self, field: &FieldInfo, phase: &ExpansionPhase, indent: &str) {
        let entry_count = match &field.value {
            FieldValue::ObjectRef { entry_count, .. } => Some(*entry_count),
            _ => None,
        };
        if let FieldValue::ObjectRef { id, .. } = &field.value
            && self.is_unavailable(*id, entry_count.flatten())
        {
            let val = format_field_value_display(&field.value, None, self.opts.show_object_ids);
            push_field_row(
                &mut self.items,
                indent,
                "? ",
                format!("{}: {val}", field.name),
                THEME.null_value,
            );
            return;
        }
        let eff = entry_count.and_then(|ec| effective_phase(ec, phase));
        let toggle = expand_toggle(&eff);
        let style = match &eff {
            Some(ExpansionPhase::Failed) => THEME.error_indicator,
            Some(ExpansionPhase::Loading) => THEME.loading_indicator,
            _ => field_value_style(&field.value),
        };
        let val =
            if let (FieldValue::ObjectRef { id, class_name, .. }, Some(ExpansionPhase::Failed)) =
                (&field.value, &eff)
            {
                let err = self
                    .data
                    .object_errors
                    .get(id)
                    .map(String::as_str)
                    .unwrap_or("Failed to resolve object");
                format_failed_label(class_name, err)
            } else {
                format_field_value_display(&field.value, eff.as_ref(), self.opts.show_object_ids)
            };
        let label = format!("{}: {val}", field.name);
        push_field_row(&mut self.items, indent, toggle, label, style);
    }

    /// `[static fields] (N)` header. `N` comes from `TreeData` via the
    /// node's own `object_id` — the count isn't carried on `NodeKind::StaticHeader`.
    fn visit_static_header(&mut self, node: &TreeNode<'_>, indent: &str) {
        let total = node
            .object_id
            .and_then(|id| self.data.object_static_fields.get(&id))
            .map(Vec::len)
            .unwrap_or(0);
        let indicator = if node.phase == ExpansionPhase::Expanded {
            "\u{25BE}"
        } else {
            "\u{25B8}"
        };
        let text = format!("{indent}{indicator} [static fields] ({total})");
        self.items.push(ListItem::new(Line::from(Span::styled(
            text,
            THEME.null_value,
        ))));
    }

    /// Ports `append_collection_entry_item`'s Loaded / Failed branches; the
    /// Snapshot-only `?` (`unavailable`) entry is delegated to
    /// [`ItemRenderer::push_unavailable_entry`] ahead of this.
    fn visit_entry(&mut self, entry: &EntryInfo, phase: &ExpansionPhase, indent: &str) {
        if let FieldValue::ObjectRef {
            id, entry_count, ..
        } = &entry.value
            && self.is_unavailable(*id, *entry_count)
        {
            self.push_unavailable_entry(entry, indent);
            return;
        }
        let eff = match &entry.value {
            FieldValue::ObjectRef { entry_count, .. } => effective_phase(*entry_count, phase),
            _ => None,
        };
        let text =
            if let (FieldValue::ObjectRef { id, class_name, .. }, Some(ExpansionPhase::Failed)) =
                (&entry.value, &eff)
            {
                let err = self
                    .data
                    .object_errors
                    .get(id)
                    .map(String::as_str)
                    .unwrap_or("Failed to resolve object");
                let failed = format_failed_label(class_name, err);
                match &entry.key {
                    Some(key) => {
                        let k = format_entry_value_text(key, false);
                        format!("{indent}! [{}] {k} => {failed}", entry.index)
                    }
                    None => format!("{indent}! [{}] {failed}", entry.index),
                }
            } else {
                StackState::format_entry_line(
                    entry,
                    indent,
                    eff.as_ref(),
                    self.opts.show_object_ids,
                )
            };
        let row_style = if matches!(eff, Some(ExpansionPhase::Failed)) {
            THEME.error_indicator
        } else {
            field_value_style(&entry.value)
        };
        self.items
            .push(ListItem::new(Line::from(Span::styled(text, row_style))));
    }

    /// Ports `append_collection_entry_item`'s `value_unavailable` branch: the
    /// `? [i] …` row for a Snapshot entry whose object has no captured data.
    fn push_unavailable_entry(&mut self, entry: &EntryInfo, indent: &str) {
        let val = format_entry_value_text(&entry.value, self.opts.show_object_ids);
        let text = match &entry.key {
            Some(key) => {
                let k = format_entry_value_text(key, false);
                format!("{indent}? [{}] {k} => {val}", entry.index)
            }
            None => format!("{indent}? [{}] {val}", entry.index),
        };
        self.items.push(ListItem::new(Line::from(Span::styled(
            text,
            THEME.null_value,
        ))));
    }

    /// Ports `append_collection_items_inner`'s chunk-section toggle line.
    fn visit_chunk_header(&mut self, offset: usize, limit: usize, state: &ChunkKind, indent: &str) {
        let end = offset + limit - 1;
        let (toggle, label) = match state {
            ChunkKind::Loading => ("~ ", format!("Loading [{offset}...{end}]")),
            ChunkKind::Loaded => ("- ", format!("[{offset}...{end}]")),
            ChunkKind::Collapsed => ("+ ", format!("[{offset}...{end}]")),
        };
        let style = if matches!(state, ChunkKind::Loading) {
            THEME.loading_indicator
        } else {
            THEME.expand_indicator
        };
        let text = format!("{indent}{toggle}{label}");
        self.items
            .push(ListItem::new(Line::from(Span::styled(text, style))));
    }

    /// Renders the unified cyclic marker for BOTH the plain/static and the
    /// navigable collection-entry cases — `render_variable_tree` draws the same
    /// `↻` line for both. Ports `append_fields_expanded`'s cyclic branch
    /// verbatim, reading the referencing field's name/class and the
    /// `self-ref`/`cyclic` label straight off the enriched node payload.
    fn visit_cyclic(&mut self, field: &FieldInfo, parent_object_id: u64, indent: &str) {
        let FieldValue::ObjectRef { id, class_name, .. } = &field.value else {
            return;
        };
        let label = if *id == parent_object_id {
            "self-ref"
        } else {
            "cyclic"
        };
        let short = class_name.rsplit('.').next().unwrap_or(class_name);
        let text = format!(
            "{indent}  {}: \u{21BB} {short} @ 0x{id:X} [{label}]",
            field.name
        );
        self.items.push(ListItem::new(Line::from(Span::styled(
            text,
            THEME.cyclic_ref,
        ))));
    }

    /// Ports `append_fields_expanded`/`render_variable_tree`'s hidden-row
    /// placeholders. Unreachable on the Live path (`node.hidden` is always
    /// `false`) — implemented faithfully for the Snapshot/favorites
    /// consumer landing in Task 3.2.
    fn visit_hidden(&mut self, node: &TreeNode<'_>) {
        match &node.kind {
            NodeKind::Var(_, idx) => {
                let text = format!("  \u{25AA} [hidden: var[{idx}]]");
                self.items.push(ListItem::new(Line::from(Span::styled(
                    text,
                    THEME.null_value,
                ))));
            }
            NodeKind::Field(field, ..) | NodeKind::Static(field, _) => {
                let text = format!("{}  \u{25AA} [hidden: {}]", self.indent(node), field.name);
                self.items.push(ListItem::new(Line::from(Span::styled(
                    text,
                    THEME.null_value,
                ))));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    //! Byte-identical oracle (Task 3.1 / 3.2a): for each fixture, `walk_tree` +
    //! `ItemRenderer` must reproduce `render_variable_tree`'s current output —
    //! content AND style, not just line count — for every row it renders. Task
    //! 3.2a extends the oracle to the previously-excluded cases: the plain and
    //! indirect cyclic refs (now byte-identical, since `NodeKind::Cyclic`
    //! carries the field + parent id) and the Snapshot `TreeRoot::Subtree` path
    //! with its `hidden × show_hidden` overlay.
    //!
    //! `render_variable_tree` never renders a `Frame` header row for
    //! `TreeRoot::Frame` (see its own "variable section" doc comment); the
    //! walker always emits one first. The Frame comparison therefore drops the
    //! walker's leading `Frame` item before comparing — documented, not a
    //! weakened assertion (see `assert_matches_legacy_render`). Subtree walks
    //! emit no such leading row, so their oracle compares in full.

    use hprof_engine::{FieldInfo, FieldValue, FrameInfo, LineNumber, VariableInfo, VariableValue};
    use ratatui::{Terminal, backend::TestBackend, widgets::List};

    use super::*;
    use crate::views::stack_view::{
        CollectionChunks, EntryIdx, FrameId, NavigationPathBuilder, StackState, StaticFieldIdx,
        VarIdx,
    };
    use crate::views::tree_render::{TreeRoot, render_variable_tree};

    fn make_frame(frame_id: u64) -> FrameInfo {
        FrameInfo {
            frame_id,
            method_name: "run".to_string(),
            class_name: "Worker".to_string(),
            source_file: "Worker.java".to_string(),
            line: LineNumber::Line(1),
            has_variables: true,
        }
    }

    fn var_ref(index: usize, id: u64) -> VariableInfo {
        VariableInfo {
            index,
            value: VariableValue::ObjectRef {
                id,
                class_name: "Object".to_string(),
                entry_count: None,
            },
        }
    }

    fn coll_var(index: usize, id: u64, count: u64) -> VariableInfo {
        VariableInfo {
            index,
            value: VariableValue::ObjectRef {
                id,
                class_name: "java.util.ArrayList".to_string(),
                entry_count: Some(count),
            },
        }
    }

    fn path0(frame_id: u64) -> crate::views::stack_view::NavigationPath {
        NavigationPathBuilder::new(FrameId(frame_id), VarIdx(0)).build()
    }

    /// Renders `items` into a wide single-column buffer and returns one
    /// signature string per row, encoding symbol + fg + bg + modifier so a
    /// styling divergence is caught, not just the text.
    fn stringify(items: Vec<ListItem<'static>>) -> Vec<String> {
        let width = 160u16;
        let height = items.len().max(1) as u16;
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let area = ratatui::layout::Rect::new(0, 0, width, height);
                f.render_widget(List::new(items), area);
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| {
                        let cell = &buf[(x, y)];
                        format!(
                            "{}\u{1}{:?}\u{1}{:?}\u{1}{:?}\u{2}",
                            cell.symbol(),
                            cell.fg,
                            cell.bg,
                            cell.modifier
                        )
                    })
                    .collect::<String>()
            })
            .collect()
    }

    /// Runs the walker + [`ItemRenderer`] over `state`/`vars`/`frame_id`,
    /// drops the leading `Frame` row (see module doc comment), and asserts
    /// the remainder is byte-identical (content + style) to
    /// `render_variable_tree`'s current output for the same live state.
    fn assert_matches_legacy_render(state: &StackState, vars: &[VariableInfo], frame_id: u64) {
        let derived = state.expansion.derive_object_phases();
        let data = TreeData {
            object_fields: &state.expansion.object_fields,
            object_static_fields: &state.expansion.object_static_fields,
            collection_chunks: &state.expansion.collection_chunks,
            object_errors: &state.expansion.object_errors,
            object_phases: &derived,
        };
        let mode = super::super::WalkMode::Live {
            expansion_phases: &state.expansion.expansion_phases,
            static_section_expanded: &state.expansion.static_section_expanded,
        };
        let opts = RenderOptions {
            show_object_ids: false,
            snapshot_mode: false,
            show_hidden: false,
        };
        let mut renderer = ItemRenderer::new(opts, &data);
        super::super::walk_tree(
            TreeRoot::Frame { vars, frame_id },
            &data,
            mode,
            &mut renderer,
        );
        let mut walked = renderer.into_items();
        assert!(
            !walked.is_empty(),
            "walk_tree on TreeRoot::Frame must emit at least the Frame row"
        );
        walked.remove(0); // drop the Frame row — render_variable_tree never emits it.

        let legacy = render_variable_tree(
            TreeRoot::Frame { vars, frame_id },
            &state.expansion.object_fields,
            &state.expansion.object_static_fields,
            &state.expansion.collection_chunks,
            &derived,
            &state.expansion.object_errors,
            RenderOptions {
                show_object_ids: false,
                snapshot_mode: false,
                show_hidden: false,
            },
            None,
            Some(&state.expansion.expansion_phases),
            None,
            Some(&state.expansion.static_section_expanded),
        );

        assert_eq!(
            walked.len(),
            legacy.len(),
            "row count mismatch (after dropping the Frame row)"
        );
        assert_eq!(
            stringify(walked),
            stringify(legacy),
            "rendered content/style mismatch"
        );
    }

    #[test]
    fn null_and_plain_var() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![
            VariableInfo {
                index: 0,
                value: VariableValue::Null,
            },
            var_ref(1, 10),
        ];
        state.toggle_expand(1, vars.clone());
        assert_matches_legacy_render(&state, &vars, 1);
    }

    #[test]
    fn expanded_object_with_fields() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![var_ref(0, 10)];
        state.toggle_expand(1, vars.clone());
        state.set_expansion_done_at_path(
            &path0(1),
            10,
            vec![
                FieldInfo {
                    name: "count".to_string(),
                    value: FieldValue::Int(7),
                },
                FieldInfo {
                    name: "child".to_string(),
                    value: FieldValue::ObjectRef {
                        id: 20,
                        class_name: "Child".to_string(),
                        entry_count: None,
                        inline_value: None,
                    },
                },
            ],
        );
        assert_matches_legacy_render(&state, &vars, 1);
    }

    #[test]
    fn zero_field_object() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![var_ref(0, 10)];
        state.toggle_expand(1, vars.clone());
        state.set_expansion_done_at_path(&path0(1), 10, vec![]);
        assert_matches_legacy_render(&state, &vars, 1);
    }

    #[test]
    fn loading_object() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![var_ref(0, 10)];
        state.toggle_expand(1, vars.clone());
        state.set_expansion_loading(&path0(1));
        assert_matches_legacy_render(&state, &vars, 1);
    }

    #[test]
    fn failed_object() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![var_ref(0, 10)];
        state.toggle_expand(1, vars.clone());
        state.set_expansion_failed(&path0(1), 10, "boom".to_string());
        assert_matches_legacy_render(&state, &vars, 1);
    }

    #[test]
    fn empty_collection_var_shows_blank_toggle() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![coll_var(0, 10, 0)];
        state.toggle_expand(1, vars.clone());
        assert_matches_legacy_render(&state, &vars, 1);
    }

    #[test]
    fn static_section_with_overflow() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![var_ref(0, 10)];
        state.toggle_expand(1, vars.clone());
        state.set_expansion_done_at_path(
            &path0(1),
            10,
            vec![FieldInfo {
                name: "instance".to_string(),
                value: FieldValue::Int(1),
            }],
        );
        let static_fields: Vec<FieldInfo> = (0..21)
            .map(|i| FieldInfo {
                name: format!("STATIC_{i}"),
                value: FieldValue::Int(i),
            })
            .collect();
        state.set_static_fields(10, static_fields);
        state.expansion.toggle_static_section(&path0(1));
        assert_matches_legacy_render(&state, &vars, 1);
    }

    #[test]
    fn static_ref_recurses_into_nested_field() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![var_ref(0, 10)];
        state.toggle_expand(1, vars.clone());
        state.set_expansion_done_at_path(
            &path0(1),
            10,
            vec![FieldInfo {
                name: "instance".to_string(),
                value: FieldValue::Int(1),
            }],
        );
        state.set_static_fields(
            10,
            vec![FieldInfo {
                name: "S_CHILD".to_string(),
                value: FieldValue::ObjectRef {
                    id: 20,
                    class_name: "Child".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        let static_path = NavigationPathBuilder::new(FrameId(1), VarIdx(0))
            .static_field(StaticFieldIdx(0))
            .build();
        state.set_expansion_done_at_path(
            &static_path,
            20,
            vec![FieldInfo {
                name: "leaf".to_string(),
                value: FieldValue::Int(42),
            }],
        );
        state.expansion.toggle_static_section(&path0(1));
        assert_matches_legacy_render(&state, &vars, 1);
    }

    fn one_entry_collection(next_id: u64, is_collection: bool) -> CollectionChunks {
        CollectionChunks {
            total_count: 1,
            eager_page: Some(hprof_engine::CollectionPage {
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

    #[test]
    fn collection_with_entries() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![coll_var(0, 200, 1)];
        state.toggle_expand(1, vars.clone());
        state
            .expansion
            .expansion_phases
            .insert(path0(1), ExpansionPhase::Expanded);
        state
            .expansion
            .collection_chunks
            .insert(200, one_entry_collection(300, false));
        let entry_path = NavigationPathBuilder::extend(path0(1))
            .collection_entry(crate::views::stack_view::CollectionId(200), EntryIdx(0))
            .build();
        state.set_expansion_done_at_path(
            &entry_path,
            300,
            vec![FieldInfo {
                name: "value".to_string(),
                value: FieldValue::Int(9),
            }],
        );
        assert_matches_legacy_render(&state, &vars, 1);
    }

    #[test]
    fn chunk_pagination() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![coll_var(0, 700, 150)];
        state.toggle_expand(1, vars.clone());
        state
            .expansion
            .expansion_phases
            .insert(path0(1), ExpansionPhase::Expanded);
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
        let page = |index: usize, offset: usize| hprof_engine::CollectionPage {
            entries: vec![entry(index)],
            total_count: 150,
            offset,
            has_more: false,
        };
        let mut chunk_pages = std::collections::HashMap::new();
        chunk_pages.insert(
            100usize,
            crate::views::stack_view::ChunkState::Loaded(page(100, 100)),
        );
        state.expansion.collection_chunks.insert(
            700,
            CollectionChunks {
                total_count: 150,
                eager_page: Some(page(0, 0)),
                chunk_pages,
            },
        );
        assert_matches_legacy_render(&state, &vars, 1);
    }

    /// Rule 3: a self-ref found within a collection ENTRY's object fields is
    /// emitted as a navigable `Field` (not `Cyclic`) — the ONE cyclic shape
    /// `ItemRenderer` can reconstruct exactly, since `NodeKind::Field`
    /// carries the referencing `FieldInfo` (name + class), unlike
    /// `NodeKind::Cyclic`.
    #[test]
    fn cyclic_field_in_collection_entry_is_navigable() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![coll_var(0, 200, 1)];
        state.toggle_expand(1, vars.clone());
        state
            .expansion
            .expansion_phases
            .insert(path0(1), ExpansionPhase::Expanded);
        state
            .expansion
            .collection_chunks
            .insert(200, one_entry_collection(300, false));
        let entry_path = NavigationPathBuilder::extend(path0(1))
            .collection_entry(crate::views::stack_view::CollectionId(200), EntryIdx(0))
            .build();
        state.set_expansion_done_at_path(
            &entry_path,
            300,
            vec![FieldInfo {
                name: "self".to_string(),
                value: FieldValue::ObjectRef {
                    id: 300,
                    class_name: "Node".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        assert_matches_legacy_render(&state, &vars, 1);
    }

    /// The enriched `NodeKind::Cyclic` now renders the plain (non-collection-
    /// entry) SELF-reference byte-identically to `render_variable_tree` — the
    /// `"{name}: ↻ {class} @ 0x{id} [self-ref]"` marker, replacing the former
    /// `plain_self_ref_cyclic_diverges_by_design` divergence documentation.
    #[test]
    fn plain_self_ref_cyclic_matches_legacy() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![var_ref(0, 100)];
        state.toggle_expand(1, vars.clone());
        state.set_expansion_done_at_path(
            &path0(1),
            100,
            vec![FieldInfo {
                name: "self".to_string(),
                value: FieldValue::ObjectRef {
                    id: 100,
                    class_name: "com.acme.Node".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        assert_matches_legacy_render(&state, &vars, 1);
    }

    /// An INDIRECT cycle (`a.child = b`, `b.parent = a`) renders the deepest
    /// ref as the `[cyclic]` marker (label differs from `self-ref` because the
    /// ref id ≠ the object being expanded) — byte-identical to the legacy path.
    #[test]
    fn indirect_cycle_cyclic_matches_legacy() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let vars = vec![var_ref(0, 100)];
        state.toggle_expand(1, vars.clone());
        state.set_expansion_done_at_path(
            &path0(1),
            100,
            vec![FieldInfo {
                name: "child".to_string(),
                value: FieldValue::ObjectRef {
                    id: 200,
                    class_name: "Node".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        let child_path = NavigationPathBuilder::extend(path0(1))
            .field(crate::views::stack_view::FieldIdx(0))
            .build();
        state.set_expansion_done_at_path(
            &child_path,
            200,
            vec![FieldInfo {
                name: "parent".to_string(),
                value: FieldValue::ObjectRef {
                    id: 100,
                    class_name: "Node".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        assert_matches_legacy_render(&state, &vars, 1);
    }

    use std::collections::{HashMap, HashSet};

    use crate::favorites::HideKey;
    use crate::views::stack_view::NavigationPath;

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

    /// Snapshot/Subtree oracle: walks `TreeRoot::Subtree` in `WalkMode::
    /// Snapshot` through `ItemRenderer::new_subtree` and asserts byte-identical
    /// equality (content + style) to `render_variable_tree(TreeRoot::Subtree,
    /// .., snapshot_mode = true, ..)`. Unlike the Frame oracle there is no
    /// leading `Frame` row to drop — the whole output compares.
    fn assert_subtree_matches_snapshot(
        root_id: u64,
        object_fields: &HashMap<u64, Vec<FieldInfo>>,
        collection_chunks: &HashMap<u64, CollectionChunks>,
        hidden_fields: &HashSet<HideKey>,
        show_hidden: bool,
    ) {
        let static_fields = HashMap::new();
        let errors = HashMap::new();
        let phases = HashMap::new();
        let collapsed: HashSet<NavigationPath> = HashSet::new();
        let data = TreeData {
            object_fields,
            object_static_fields: &static_fields,
            collection_chunks,
            object_errors: &errors,
            object_phases: &phases,
        };
        let mode = super::super::WalkMode::Snapshot {
            local_collapsed: &collapsed,
            hidden_fields,
            show_hidden,
        };
        let mut renderer = ItemRenderer::new_subtree(
            RenderOptions {
                show_object_ids: false,
                snapshot_mode: true,
                show_hidden,
            },
            &data,
        );
        super::super::walk_tree(TreeRoot::Subtree { root_id }, &data, mode, &mut renderer);
        let walked = renderer.into_items();

        let legacy = render_variable_tree(
            TreeRoot::Subtree { root_id },
            object_fields,
            &static_fields,
            collection_chunks,
            &phases,
            &errors,
            RenderOptions {
                show_object_ids: false,
                snapshot_mode: true,
                show_hidden,
            },
            Some(hidden_fields),
            None,
            Some(&collapsed),
            None,
        );
        assert_eq!(walked.len(), legacy.len(), "subtree row count mismatch");
        assert_eq!(
            stringify(walked),
            stringify(legacy),
            "subtree content/style mismatch"
        );
    }

    #[test]
    fn subtree_snapshot_object_matches_legacy() {
        let mut object_fields = HashMap::new();
        object_fields.insert(10u64, vec![int_field("x", 1), ref_field("child", 20)]);
        object_fields.insert(20u64, vec![int_field("y", 2)]);
        assert_subtree_matches_snapshot(
            10,
            &object_fields,
            &HashMap::new(),
            &HashSet::new(),
            false,
        );
    }

    #[test]
    fn subtree_snapshot_collection_matches_legacy() {
        let object_fields = HashMap::new();
        let mut chunks = HashMap::new();
        chunks.insert(
            500u64,
            CollectionChunks {
                total_count: 2,
                eager_page: Some(hprof_engine::CollectionPage {
                    entries: vec![
                        hprof_engine::EntryInfo {
                            index: 0,
                            key: None,
                            value: FieldValue::Int(7),
                        },
                        hprof_engine::EntryInfo {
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
        assert_subtree_matches_snapshot(500, &object_fields, &chunks, &HashSet::new(), false);
    }

    #[test]
    fn subtree_snapshot_hidden_matches_legacy_both_show_hidden_values() {
        let mut object_fields = HashMap::new();
        object_fields.insert(10u64, vec![int_field("secret", 1), int_field("visible", 2)]);
        let mut hidden = HashSet::new();
        hidden.insert(HideKey::Field {
            parent_id: 10,
            field_idx: 0,
        });
        assert_subtree_matches_snapshot(10, &object_fields, &HashMap::new(), &hidden, false);
        assert_subtree_matches_snapshot(10, &object_fields, &HashMap::new(), &hidden, true);
    }

    /// Renders a `TreeRoot::Subtree` in Snapshot mode through the flipped
    /// `render_variable_tree` adapter and returns one plain-text row per item.
    fn snapshot_subtree_text(
        root_id: u64,
        object_fields: &HashMap<u64, Vec<FieldInfo>>,
        collection_chunks: &HashMap<u64, CollectionChunks>,
    ) -> Vec<String> {
        let static_fields = HashMap::new();
        let errors = HashMap::new();
        let phases = HashMap::new();
        let hidden: HashSet<HideKey> = HashSet::new();
        let collapsed: HashSet<NavigationPath> = HashSet::new();
        let items = render_variable_tree(
            TreeRoot::Subtree { root_id },
            object_fields,
            &static_fields,
            collection_chunks,
            &phases,
            &errors,
            RenderOptions {
                show_object_ids: false,
                snapshot_mode: true,
                show_hidden: false,
            },
            Some(&hidden),
            None,
            Some(&collapsed),
            None,
        );
        let width = 120u16;
        let height = items.len().max(1) as u16;
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let area = ratatui::layout::Rect::new(0, 0, width, height);
                f.render_widget(List::new(items), area);
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// New (3.2b) fixture: a Snapshot object-ref whose target has no captured
    /// data must render the `?` unavailable marker (not `+`), exactly as the
    /// legacy `object_ref_state` did. The oracle also proves the adapter and
    /// the walker+`ItemRenderer` agree byte-for-byte on the row.
    #[test]
    fn subtree_snapshot_unavailable_ref_renders_question_marker() {
        let mut object_fields = HashMap::new();
        object_fields.insert(10u64, vec![ref_field("ghost", 99)]);
        assert_subtree_matches_snapshot(
            10,
            &object_fields,
            &HashMap::new(),
            &HashSet::new(),
            false,
        );
        let rows = snapshot_subtree_text(10, &object_fields, &HashMap::new());
        assert!(
            rows.iter().any(|r| r.contains("? ghost")),
            "expected `?` unavailable marker, got: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.contains("+ ghost")),
            "must not render `+` for an unavailable ref, got: {rows:?}"
        );
    }

    /// New (3.2b) fixture: a Snapshot collection whose entry is an object ref
    /// exercises the `CollEntryObj` expansion path and the hidden overlay
    /// inside a collection entry. Byte-identical across `hidden × show_hidden`.
    #[test]
    fn subtree_snapshot_collection_object_entry_matches_legacy() {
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
                eager_page: Some(hprof_engine::CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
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
        let mut hidden = HashSet::new();
        hidden.insert(HideKey::Field {
            parent_id: 600,
            field_idx: 0,
        });
        assert_subtree_matches_snapshot(500, &object_fields, &chunks, &HashSet::new(), false);
        assert_subtree_matches_snapshot(500, &object_fields, &chunks, &hidden, false);
        assert_subtree_matches_snapshot(500, &object_fields, &chunks, &hidden, true);
    }
}
