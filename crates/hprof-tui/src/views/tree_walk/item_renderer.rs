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
//! Scope: LIVE mode only (Task 3.1). `render_variable_tree` is not rewired to
//! use this visitor yet — that lands in Task 3.2, along with
//! `TreeRoot::Subtree` / `WalkMode::Snapshot` support and the `unavailable`
//! (`?`) row handling that only applies in Snapshot mode.
//!
//! Two known gaps are documented in the task report rather than papered
//! over: `NodeKind::Frame`'s label text (needs `FrameInfo`, not carried by
//! the node — `render_variable_tree` doesn't render this row either, see
//! its own "variable section" doc comment) and `NodeKind::Cyclic`'s marker
//! text (needs the referencing field's name/class, not carried by the
//! node).

// `ItemRenderer` has no production caller yet — `StackState::build_items_with_
// object_ids` keeps calling `render_variable_tree` until Task 3.2 rewires it
// onto this visitor. Exercised today only by this module's own oracle tests.
#![allow(dead_code)]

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
    /// Open plain-object stack for the collection-entry cyclic-ref
    /// detection (contract rule 3): `(owner_path, owner_object_id)`,
    /// mirroring the walker's own per-subtree `visited: HashSet<u64>`.
    /// Popped once a visited node's path is no longer a descendant of the
    /// top entry (`NavigationPath::starts_with`).
    ancestors: Vec<(NavigationPath, u64)>,
}

impl<'a> ItemRenderer<'a> {
    /// Creates an empty renderer for a single [`walk_tree`](super::walk_tree) run.
    pub(crate) fn new(opts: RenderOptions, data: &'a TreeData<'a>) -> Self {
        Self {
            items: Vec::new(),
            opts,
            data,
            ancestors: Vec::new(),
        }
    }

    /// Consumes the renderer, returning the accumulated items.
    pub(crate) fn into_items(self) -> Vec<ListItem<'static>> {
        self.items
    }

    /// Pops ancestors whose subtree the current node has left.
    fn sync_ancestors(&mut self, node: &TreeNode<'_>) {
        while let Some((anc_path, _)) = self.ancestors.last() {
            if node.path.starts_with(anc_path) {
                break;
            }
            self.ancestors.pop();
        }
    }

    /// Pushes `node` onto the ancestor stack when the walker will recurse
    /// into it as a plain (non-collection) object's own fields.
    fn push_ancestor_if_owner(&mut self, node: &TreeNode<'_>) {
        if node.phase != ExpansionPhase::Expanded {
            return;
        }
        let Some(id) = node.object_id else { return };
        let owns_children = match &node.kind {
            NodeKind::Var(v, _) => is_plain_var_ref(&v.value),
            NodeKind::Static(f, _) => is_plain_field_ref(&f.value),
            NodeKind::Entry(e) => is_plain_field_ref(&e.value),
            NodeKind::Field(f, _) => {
                is_plain_field_ref(&f.value) && !self.ancestors.iter().any(|(_, oid)| *oid == id)
            }
            _ => false,
        };
        if owns_children {
            self.ancestors.push((node.path.clone(), id));
        }
    }

    /// `self-ref` when `id` equals the innermost open ancestor, else `cyclic`
    /// — matches `expansion.rs`'s `append_fields_expanded` label choice.
    fn cyclic_label(&self, id: u64) -> &'static str {
        if self.ancestors.last().map(|(_, oid)| *oid) == Some(id) {
            "self-ref"
        } else {
            "cyclic"
        }
    }
}

/// A non-collection (`entry_count: None`) object-ref variable — the shape
/// the walker recurses into via `walk_object_children`, not `walk_collection`.
fn is_plain_var_ref(v: &VariableValue) -> bool {
    matches!(
        v,
        VariableValue::ObjectRef {
            entry_count: None,
            ..
        }
    )
}

/// A non-collection (`entry_count: None`) object-ref field/entry — same
/// shape as [`is_plain_var_ref`], for the `FieldValue` payload kinds
/// (`Field`, `Static`, `Entry` all share it).
fn is_plain_field_ref(v: &FieldValue) -> bool {
    matches!(
        v,
        FieldValue::ObjectRef {
            entry_count: None,
            ..
        }
    )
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

/// Per-`NodeKind` extra `"  "` units on top of `depth - 1`, for the four
/// kinds hand-formatted directly (no separate toggle span) at their
/// *parent's* unchanged path — one level deeper than that raw depth alone
/// implies. `Overflow` sits as a sibling of the static field rows (one
/// level past its own header), hence `2` rather than `1`.
fn own_bump(kind: &NodeKind<'_>) -> usize {
    match kind {
        NodeKind::StaticHeader | NodeKind::Loading | NodeKind::Cyclic { .. } => 1,
        NodeKind::Overflow { .. } => 2,
        _ => 0,
    }
}

/// Computes the exact `"  "`-unit indent the legacy `append_*` functions
/// build for `node`, from `node.depth` plus the two corrections above.
/// See the task report for the empirical derivation (traced against
/// `render_variable_tree` for every `NodeKind`).
fn indent(node: &TreeNode<'_>) -> String {
    let bump = own_bump(&node.kind) + usize::from(in_static_section(&node.path));
    "  ".repeat(node.depth.saturating_sub(1) + bump)
}

/// Suppresses the toggle for empty collections (`entry_count == Some(0)`),
/// mirroring `object_ref_state`'s early return. `unavailable` (Snapshot-only
/// `?` rows) is not modelled — always `false` on the Live path this task
/// covers.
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
        self.sync_ancestors(node);
        if node.hidden {
            self.visit_hidden(node);
            return;
        }
        self.dispatch(node);
        self.push_ancestor_if_owner(node);
    }
}

impl ItemRenderer<'_> {
    fn dispatch(&mut self, node: &TreeNode<'_>) {
        let ind = indent(node);
        match &node.kind {
            NodeKind::Frame { frame_id, expanded } => self.visit_frame(*frame_id, *expanded, &ind),
            NodeKind::Var(var, idx) => self.visit_var(var, *idx, &node.phase, &ind),
            NodeKind::Field(field, _) => self.visit_field(field, &node.phase, &ind),
            NodeKind::Static(field, _) => self.visit_field_row(field, &node.phase, &ind),
            NodeKind::StaticHeader => self.visit_static_header(node, &ind),
            NodeKind::Entry(entry) => self.visit_entry(entry, &node.phase, &ind),
            NodeKind::ChunkHeader {
                offset,
                limit,
                state,
            } => self.visit_chunk_header(*offset, *limit, state, &ind),
            NodeKind::NoFields => self.push_plain(&ind, "(no fields)", THEME.null_value),
            NodeKind::Cyclic { object_id } => self.visit_cyclic(*object_id, &ind),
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

    /// Dispatches an instance-field `Field` node: the collection-entry
    /// navigable-cyclic case (contract rule 3) first, else a plain field row.
    fn visit_field(&mut self, field: &FieldInfo, phase: &ExpansionPhase, indent: &str) {
        if let FieldValue::ObjectRef { id, .. } = &field.value
            && self.ancestors.iter().any(|(_, oid)| *oid == *id)
        {
            self.render_cyclic_field(field, *id, indent);
            return;
        }
        self.visit_field_row(field, phase, indent);
    }

    /// Ports `render_single_field`'s formatting core (Live mode: `unavailable`
    /// is always `false`, so the Snapshot-only `?` branch is not modelled).
    fn visit_field_row(&mut self, field: &FieldInfo, phase: &ExpansionPhase, indent: &str) {
        let entry_count = match &field.value {
            FieldValue::ObjectRef { entry_count, .. } => Some(*entry_count),
            _ => None,
        };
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

    /// Ports the inline cyclic-marker branch of `append_fields_expanded`,
    /// reachable here only through the navigable CollEntryObj `Field` case
    /// (rule 3) — the referencing field's name/class ARE available on this
    /// node's payload, unlike the plain `NodeKind::Cyclic` case below.
    fn render_cyclic_field(&mut self, field: &FieldInfo, id: u64, indent: &str) {
        let FieldValue::ObjectRef { class_name, .. } = &field.value else {
            return;
        };
        let label = self.cyclic_label(id);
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

    /// Ports `append_collection_entry_item`'s Live-mode branches (`unavailable`
    /// is always `false` here, so the Snapshot-only `?` branch is skipped).
    fn visit_entry(&mut self, entry: &EntryInfo, phase: &ExpansionPhase, indent: &str) {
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

    /// Best-effort placeholder — see the module doc comment.
    /// `NodeKind::Cyclic` carries only `object_id`: the referencing field's
    /// name and class (needed for the exact `"{name}: ↻ {class} @ 0x{id}
    /// [{label}]"` text) are not on the node and cannot be recovered from
    /// `TreeData` (which is keyed by object id, not by referrer).
    fn visit_cyclic(&mut self, object_id: u64, indent: &str) {
        let label = self.cyclic_label(object_id);
        let text = format!("{indent}  \u{21BB} 0x{object_id:X} [{label}]");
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
            NodeKind::Field(field, _) | NodeKind::Static(field, _) => {
                let text = format!("{}  \u{25AA} [hidden: {}]", indent(node), field.name);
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
    //! Byte-identical oracle (Task 3.1): for each fixture, `walk_tree` +
    //! `ItemRenderer` on `TreeRoot::Frame` (Live mode) must reproduce
    //! `render_variable_tree`'s current output — content AND style, not just
    //! line count — for every row `render_variable_tree` itself renders.
    //!
    //! `render_variable_tree` never renders a `Frame` header row for
    //! `TreeRoot::Frame` (see its own "variable section" doc comment); the
    //! walker always emits one first. The comparison therefore drops the
    //! walker's leading `Frame` item before comparing — documented, not a
    //! weakened assertion (see `assert_matches_legacy_render`).
    //!
    //! The plain (non-collection-entry) cyclic-ref case is deliberately
    //! EXCLUDED from the byte-identical assertions: `NodeKind::Cyclic`
    //! cannot carry the referencing field's name/class (see the module doc
    //! comment and the task report). `cyclic_field_in_collection_entry_is_navigable`
    //! covers the ONE cyclic shape that IS fully reconstructable and asserts
    //! it exactly; `plain_self_ref_cyclic_diverges_by_design` documents the
    //! other shape's expected divergence instead of asserting false equality.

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
        let data = TreeData {
            object_fields: &state.expansion.object_fields,
            object_static_fields: &state.expansion.object_static_fields,
            collection_chunks: &state.expansion.collection_chunks,
            object_errors: &state.expansion.object_errors,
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

        let derived = state.expansion.derive_object_phases();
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

    /// Documents (does NOT assert false equality for) the one known
    /// divergence: `NodeKind::Cyclic` cannot carry the referencing field's
    /// name/class, so `ItemRenderer` cannot reproduce
    /// `expansion.rs`'s `"{name}: ↻ {class} @ 0x{id} [self-ref]"` text for a
    /// plain (non-collection-entry) self-reference. See the module doc
    /// comment and the task report for the full writeup.
    #[test]
    fn plain_self_ref_cyclic_diverges_by_design() {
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
                    class_name: "Node".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );

        let data = TreeData {
            object_fields: &state.expansion.object_fields,
            object_static_fields: &state.expansion.object_static_fields,
            collection_chunks: &state.expansion.collection_chunks,
            object_errors: &state.expansion.object_errors,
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
            TreeRoot::Frame {
                vars: &vars,
                frame_id: 1,
            },
            &data,
            mode,
            &mut renderer,
        );
        let mut walked = renderer.into_items();
        walked.remove(0);
        let produced = stringify(walked).join("");

        let derived = state.expansion.derive_object_phases();
        let legacy = render_variable_tree(
            TreeRoot::Frame {
                vars: &vars,
                frame_id: 1,
            },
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
        let expected = stringify(legacy).join("");

        assert!(
            produced != expected,
            "expected a known divergence (missing field name/class on \
             NodeKind::Cyclic) — if this now passes, the payload gap was \
             closed and this test (plus the module doc comment) should be \
             updated to assert equality instead"
        );
    }
}
