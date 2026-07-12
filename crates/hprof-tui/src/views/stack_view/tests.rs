use hprof_engine::{
    CollectionPage, FieldInfo, FieldValue, FrameInfo, LineNumber, VariableInfo, VariableValue,
};
use ratatui::widgets::{List, ListItem};

use super::expansion::ExpansionRegistry;
use super::*;
use crate::theme::THEME;

fn make_frame(frame_id: u64) -> FrameInfo {
    FrameInfo {
        frame_id,
        method_name: format!("method{}", frame_id),
        class_name: format!("Class{}", frame_id),
        source_file: format!("Class{}.java", frame_id),
        line: LineNumber::Line(1),
        has_variables: false,
    }
}

fn make_var(index: usize, object_id: u64) -> VariableInfo {
    VariableInfo {
        index,
        value: if object_id == 0 {
            VariableValue::Null
        } else {
            VariableValue::ObjectRef {
                id: object_id,
                class_name: "Object".to_string(),
                entry_count: None,
            }
        },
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

/// A collection-typed local variable (`ObjectRef` carrying `entry_count`), used
/// to build a walker-visible collection whose entry/field rows are emitted.
fn make_collection_var(index: usize, object_id: u64, entry_count: u64) -> VariableInfo {
    VariableInfo {
        index,
        value: VariableValue::ObjectRef {
            id: object_id,
            class_name: "Object[]".to_string(),
            entry_count: Some(entry_count),
        },
    }
}

// --- Helper constructors for RenderCursor ---

fn rc_frame(frame_id: u64) -> RenderCursor {
    RenderCursor::At(NavigationPathBuilder::frame_only(FrameId(frame_id)))
}

fn rc_var(frame_id: u64, var_idx: usize) -> RenderCursor {
    RenderCursor::At(NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx)).build())
}

fn rc_field(frame_id: u64, var_idx: usize, field_path: &[usize]) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::At(b.build())
}

fn rc_static_field(
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
    static_idx: usize,
) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::At(b.static_field(StaticFieldIdx(static_idx)).build())
}

fn rc_loading(frame_id: u64, var_idx: usize, field_path: &[usize]) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::LoadingNode(b.build())
}

fn rc_cyclic(frame_id: u64, var_idx: usize, field_path: &[usize]) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::CyclicNode(b.build())
}

#[allow(dead_code)]
fn rc_section_header(frame_id: u64, var_idx: usize, field_path: &[usize]) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::SectionHeader(b.build())
}

#[allow(dead_code)]
fn rc_overflow(frame_id: u64, var_idx: usize, field_path: &[usize]) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::OverflowRow(b.build())
}

fn rc_coll_entry(
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
    coll_id: u64,
    entry_idx: usize,
) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::At(
        b.collection_entry(CollectionId(coll_id), EntryIdx(entry_idx))
            .build(),
    )
}

fn rc_coll_entry_field(
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
    coll_id: u64,
    entry_idx: usize,
    obj_field_path: &[usize],
) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    b = b.collection_entry(CollectionId(coll_id), EntryIdx(entry_idx));
    for &fi in obj_field_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::At(b.build())
}

#[allow(dead_code)]
fn rc_chunk_section(
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
    coll_id: u64,
    chunk_offset: usize,
) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    let path = b
        .collection_entry(CollectionId(coll_id), EntryIdx(chunk_offset))
        .build();
    RenderCursor::ChunkSection(path, ChunkOffset(chunk_offset))
}

#[allow(dead_code)]
fn rc_static_obj_field(
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
    static_idx: usize,
    obj_field_path: &[usize],
) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    b = b.static_field(StaticFieldIdx(static_idx));
    for &fi in obj_field_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::At(b.build())
}

#[allow(dead_code)]
fn rc_coll_entry_static_field(
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
    coll_id: u64,
    entry_idx: usize,
    obj_field_path: &[usize],
    static_idx: usize,
) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    b = b.collection_entry(CollectionId(coll_id), EntryIdx(entry_idx));
    for &fi in obj_field_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::At(b.static_field(StaticFieldIdx(static_idx)).build())
}

#[allow(dead_code, clippy::too_many_arguments)]
fn rc_coll_entry_static_obj_field(
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
    coll_id: u64,
    entry_idx: usize,
    obj_field_path: &[usize],
    static_idx: usize,
    static_obj_path: &[usize],
) -> RenderCursor {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    b = b.collection_entry(CollectionId(coll_id), EntryIdx(entry_idx));
    for &fi in obj_field_path {
        b = b.field(FieldIdx(fi));
    }
    b = b.static_field(StaticFieldIdx(static_idx));
    for &fi in static_obj_path {
        b = b.field(FieldIdx(fi));
    }
    RenderCursor::At(b.build())
}

fn path_field(frame_id: u64, var_idx: usize, field_path: &[usize]) -> NavigationPath {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    b.build()
}

fn path_coll_entry(
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
    coll_id: u64,
    entry_idx: usize,
) -> NavigationPath {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    b.collection_entry(CollectionId(coll_id), EntryIdx(entry_idx))
        .build()
}

// --- Task 5.5: build_items indentation test ---

fn item_text(item: ListItem<'static>) -> String {
    use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};
    let area = Rect::new(0, 0, 120, 1);
    let mut buf = Buffer::empty(area);
    Widget::render(List::new(vec![item]), area, &mut buf);
    buf.content
        .iter()
        .map(|c| c.symbol())
        .collect::<String>()
        .trim_end()
        .to_string()
}

// --- Story 9.1: Failed-state tests (AC1–AC5) ---

fn rendered_fg_at(item: ListItem<'static>, col: u16) -> ratatui::style::Color {
    use ratatui::{buffer::Buffer, layout::Rect, style::Color, widgets::Widget};
    let area = Rect::new(0, 0, 120, 1);
    let mut buf = Buffer::empty(area);
    Widget::render(List::new(vec![item]), area, &mut buf);
    buf.cell((col, 0)).map(|c| c.fg).unwrap_or(Color::Reset)
}

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

fn nav_hash(path: &NavigationPath) -> u64 {
    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    h.finish()
}

/// Basic frame/variable navigation and frame label formatting.
mod cursor_tests {
    use super::*;

    // ---------------------------------------------------------------------------
    // Basic navigation tests
    // ---------------------------------------------------------------------------

    #[test]
    fn new_with_three_frames_selects_frame_0() {
        let frames = vec![make_frame(1), make_frame(2), make_frame(3)];
        let state = StackState::new(frames);
        assert_eq!(state.cursor(), &rc_frame(1));
    }

    #[test]
    fn move_down_on_three_frames_with_no_expanded_moves_to_frame_1() {
        let frames = vec![make_frame(1), make_frame(2), make_frame(3)];
        let mut state = StackState::new(frames);
        state.move_down();
        assert_eq!(state.cursor(), &rc_frame(2));
    }

    #[test]
    fn move_up_at_frame_0_does_nothing() {
        let frames = vec![make_frame(1), make_frame(2), make_frame(3)];
        let mut state = StackState::new(frames);
        state.move_up();
        assert_eq!(state.cursor(), &rc_frame(1));
    }

    #[test]
    fn toggle_expand_with_vars_then_move_down_moves_to_var_0() {
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var(0, 1), make_var(1, 2)];
        state.toggle_expand(10, vars);
        state.move_down();
        assert_eq!(state.cursor(), &rc_var(10, 0));
    }

    #[test]
    fn move_down_past_last_var_of_expanded_frame_moves_to_next_frame() {
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var(0, 1)];
        state.toggle_expand(10, vars);
        state.move_down(); // → Var{10,0}
        state.move_down(); // → Frame(20)
        assert_eq!(state.cursor(), &rc_frame(20));
    }

    #[test]
    fn toggle_expand_on_already_expanded_frame_collapses_it() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var(0, 1)]);
        assert!(state.is_expanded(10));
        state.toggle_expand(10, vec![]);
        assert!(!state.is_expanded(10));
    }

    #[test]
    fn toggle_expand_collapse_from_var_cursor_resets_to_frame_and_navigation_works() {
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var(0, 1)]);
        state.move_down(); // → rc_var(10,0)
        assert_eq!(state.cursor(), &rc_var(10, 0));
        state.toggle_expand(10, vec![]);
        assert_eq!(state.cursor(), &rc_frame(10));
        state.move_down();
        assert_eq!(state.cursor(), &rc_frame(20));
        state.move_up();
        assert_eq!(state.cursor(), &rc_frame(10));
    }

    #[test]
    fn selected_frame_id_returns_correct_frame_id() {
        let frames = vec![make_frame(42), make_frame(99)];
        let state = StackState::new(frames);
        assert_eq!(state.selected_frame_id(), Some(42));
    }

    #[test]
    fn format_frame_label_keeps_line_metadata_when_source_file_missing() {
        let frame = FrameInfo {
            frame_id: 1,
            method_name: "run".to_string(),
            class_name: "Thread".to_string(),
            source_file: String::new(),
            line: LineNumber::Native,
            has_variables: false,
        };
        assert_eq!(format_frame_label(&frame), "Thread.run() (native)");
    }

    #[test]
    fn format_frame_label_with_source_file_and_line_number() {
        let frame = FrameInfo {
            frame_id: 1,
            method_name: "run".to_string(),
            class_name: "Thread".to_string(),
            source_file: "Thread.java".to_string(),
            line: LineNumber::Line(42),
            has_variables: false,
        };
        assert_eq!(format_frame_label(&frame), "Thread.run() [Thread.java:42]");
    }

    #[test]
    fn new_with_empty_frames_returns_none_for_selected_frame_id() {
        let state = StackState::new(vec![]);
        assert_eq!(state.selected_frame_id(), None);
    }
}

/// Object expansion state machine: loading, done, failed, and cancel transitions.
mod expansion_lifecycle_tests {
    use super::*;

    // --- Task 10: Object expansion phase tests ---

    #[test]
    fn set_expansion_loading_changes_phase_to_loading() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let path = path_field(1, 0, &[]);
        state.set_expansion_loading(&path);
        assert_eq!(
            state.expansion_state_for_path(&path),
            ExpansionPhase::Loading
        );
    }

    #[test]
    fn set_expansion_done_changes_phase_to_expanded() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let path = path_field(1, 0, &[]);
        state.set_expansion_done_at_path(&path, 42, vec![]);
        assert_eq!(
            state.expansion_state_for_path(&path),
            ExpansionPhase::Expanded
        );
    }

    #[test]
    fn set_expansion_failed_changes_phase_to_failed() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let path = path_field(1, 0, &[]);
        state.set_expansion_failed(&path, 42, "err".to_string());
        assert_eq!(
            state.expansion_state_for_path(&path),
            ExpansionPhase::Failed
        );
    }

    #[test]
    fn set_expansion_failed_recovers_cursor_from_loading_node_top_level() {
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        let var_path = path_field(10, 0, &[]);
        state.set_expansion_loading(&var_path);
        state.move_down(); // → rc_var(10,0)
        state.move_down(); // → LoadingNode
        assert!(
            matches!(state.cursor(), RenderCursor::LoadingNode(_)),
            "precondition: cursor is on loading node"
        );
        state.set_expansion_failed(&var_path, 99, "err".to_string());
        assert_eq!(
            state.cursor(),
            &rc_var(10, 0),
            "cursor must snap to parent after failure"
        );
        state.move_down();
        assert_eq!(state.cursor(), &rc_frame(20));
    }

    #[test]
    fn set_expansion_failed_recovers_cursor_from_loading_node_nested_field() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields = vec![FieldInfo {
            name: "child".to_string(),
            value: FieldValue::ObjectRef {
                id: 200,
                class_name: "Child".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        let var_path = path_field(10, 0, &[]);
        state.set_expansion_done_at_path(&var_path, 100, fields);
        let child_path = path_field(10, 0, &[0]);
        state.set_expansion_loading(&child_path);
        state.move_down(); // → rc_var(10,0)
        state.move_down(); // → rc_field(10,0,[0])
        state.move_down(); // → LoadingNode
        assert!(
            matches!(state.cursor(), RenderCursor::LoadingNode(_)),
            "precondition: cursor is on nested loading node"
        );
        state.set_expansion_failed(&child_path, 200, "boom".to_string());
        assert_eq!(
            state.cursor(),
            &rc_field(10, 0, &[0]),
            "cursor must snap to parent field after nested failure"
        );
    }

    #[test]
    fn cancel_expansion_on_loading_reverts_to_collapsed() {
        let mut state = StackState::new(vec![make_frame(1)]);
        let path = path_field(1, 0, &[]);
        state.set_expansion_loading(&path);
        state.cancel_expansion(&path);
        assert_eq!(
            state.expansion_state_for_path(&path),
            ExpansionPhase::Collapsed
        );
    }
}

/// Flat item list rendering: loading nodes, field rows, and failed expansions.
mod flat_items_tests {
    use super::*;

    #[test]
    fn flat_items_loading_object_includes_loading_node() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        let var_path = path_field(10, 0, &[]);
        state.set_expansion_loading(&var_path);
        let flat = state.flat_items();
        assert!(flat.contains(&rc_loading(10, 0, &[])));
    }

    #[test]
    fn flat_items_expanded_with_two_fields_includes_two_object_field_nodes() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        let fields = vec![
            FieldInfo {
                name: "a".to_string(),
                value: FieldValue::Int(1),
            },
            FieldInfo {
                name: "b".to_string(),
                value: FieldValue::Int(2),
            },
        ];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 99, fields);
        let flat = state.flat_items();
        assert!(flat.contains(&rc_field(10, 0, &[0])));
        assert!(flat.contains(&rc_field(10, 0, &[1])));
    }

    #[test]
    fn move_down_from_on_var_expanded_moves_to_first_object_field() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        let fields = vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(7),
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 99, fields);
        state.move_down();
        assert_eq!(state.cursor(), &rc_var(10, 0));
        state.move_down();
        assert_eq!(state.cursor(), &rc_field(10, 0, &[0]));
    }

    #[test]
    fn move_down_past_last_object_field_moves_to_next_frame() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        let fields = vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(7),
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 99, fields);
        state.move_down(); // Frame → Var
        state.move_down(); // Var → Field
        state.move_down(); // Field → Frame(20)
        assert_eq!(state.cursor(), &rc_frame(20));
    }

    #[test]
    fn selected_loading_object_id_on_loading_node_returns_object_id() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 42)];
        state.toggle_expand(10, vars);
        let var_path = path_field(10, 0, &[]);
        state.set_expansion_loading(&var_path);
        state.move_down(); // → rc_var(10,0)
        state.move_down(); // → LoadingNode
        assert_eq!(state.selected_loading_object_id(), Some(42));
    }

    #[test]
    fn flat_items_expanded_zero_field_object_emits_info_row() {
        // Frame(10) with one ObjectRef var expanded to a resolved 0-field object.
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        // Mark as Expanded with an empty field list.
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 99, vec![]);
        let flat = state.flat_items();
        assert!(
            !flat
                .iter()
                .any(|c| matches!(c, RenderCursor::LoadingNode(_))),
            "Expanded object with 0 fields must NOT emit \
             LoadingNode: {flat:?}"
        );
        // Alignment: one cursor per rendered line, including "(no fields)".
        assert_eq!(state.flat_items().len(), state.build_items().len());
        state.move_down(); // Frame(10) -> Var(10,0)
        state.move_down(); // Var(10,0) -> InfoRow "(no fields)"
        assert!(matches!(state.cursor(), RenderCursor::InfoRow(_)));

        // R3: the ONLY test that drives classify_cursor(InfoRow) -> Inert end-to-end.
        // Inert-but-navigable: Expand/Toggle no-op, Collapse -> parent (Left).
        use crate::app::cursor_command::{Intent, NodeCommand, classify_cursor, command_for};
        let node = classify_cursor(&state);
        assert_eq!(command_for(node.clone(), Intent::Expand), None);
        assert_eq!(command_for(node.clone(), Intent::Toggle), None);
        assert_eq!(
            command_for(node, Intent::Collapse),
            Some(NodeCommand::NavigateToParent)
        );
    }

    // --- Task 4.5 / 5.5: depth-2 navigation and indentation tests ---

    #[test]
    fn flat_items_depth2_expansion_emits_correct_cursor_sequence() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields_100 = vec![FieldInfo {
            name: "child".to_string(),
            value: FieldValue::ObjectRef {
                id: 200,
                class_name: "Foo".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields_100);
        let fields_200 = vec![FieldInfo {
            name: "val".to_string(),
            value: FieldValue::Int(7),
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[0]), 200, fields_200);
        let flat = state.flat_items();
        assert!(flat.contains(&rc_field(10, 0, &[0])));
        assert!(flat.contains(&rc_field(10, 0, &[0, 0])));
    }

    #[test]
    fn selected_field_ref_id_returns_object_ref_id_for_nested_field() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields = vec![FieldInfo {
            name: "child".to_string(),
            value: FieldValue::ObjectRef {
                id: 200,
                class_name: "Bar".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields);
        state.set_cursor(rc_field(10, 0, &[0]));
        assert_eq!(state.selected_field_ref_id(), Some(200));
    }

    #[test]
    fn selected_field_ref_id_returns_none_for_non_object_ref_field() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields = vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(42),
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields);
        state.set_cursor(rc_field(10, 0, &[0]));
        assert_eq!(state.selected_field_ref_id(), None);
    }

    #[test]
    fn build_items_depth1_field_has_correct_indent() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        let fields = vec![FieldInfo {
            name: "count".to_string(),
            value: FieldValue::Int(5),
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 99, fields);
        let items = state.build_items();
        assert_eq!(items.len(), 3);
        let text = item_text(items[2].clone());
        assert!(
            text.starts_with("      ") && !text.starts_with("        "),
            "depth-1 field must have 4+2 indent, got: {text:?}"
        );
    }

    #[test]
    fn build_items_depth2_field_has_correct_indent() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        let fields_99 = vec![FieldInfo {
            name: "child".to_string(),
            value: FieldValue::ObjectRef {
                id: 200,
                class_name: "Foo".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 99, fields_99);
        let fields_200 = vec![FieldInfo {
            name: "val".to_string(),
            value: FieldValue::Int(7),
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[0]), 200, fields_200);
        let items = state.build_items();
        assert_eq!(items.len(), 4);
        let depth1 = item_text(items[2].clone());
        assert!(
            depth1.starts_with("    - "),
            "depth-1 ObjectRef field must have toggle prefix, got: {depth1:?}"
        );
        let depth2 = item_text(items[3].clone());
        assert!(
            depth2.starts_with("        ") && !depth2.starts_with("          "),
            "depth-2 field must have 6+2 indent, got: {depth2:?}"
        );
    }

    #[test]
    fn build_items_failed_expansion_shows_error_inline_on_var_row() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        let var_path = path_field(10, 0, &[]);
        state.set_expansion_failed(&var_path, 99, "object not found".to_string());
        let items = state.build_items();
        assert_eq!(
            items.len(),
            2,
            "expect no child row for Failed — got {}",
            items.len()
        );
        let text = item_text(items[1].clone());
        assert!(
            text.contains("! "),
            "var row must contain '! ' prefix, got: {text:?}"
        );
        assert!(
            text.contains("object not found"),
            "var row must contain the stored error message, got: {text:?}"
        );
    }

    #[test]
    fn enter_on_failed_var_is_noop() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 42)];
        state.toggle_expand(10, vars);
        let var_path = path_field(10, 0, &[]);
        state.set_expansion_failed(&var_path, 42, "object absent".to_string());
        assert_eq!(
            state.expansion_state_for_path(&var_path),
            ExpansionPhase::Failed,
        );
        let flat = state.flat_items();
        assert!(
            flat.contains(&rc_var(10, 0)),
            "Failed var must stay in flat_items: {flat:?}"
        );
        assert!(
            !flat
                .iter()
                .any(|c| matches!(c, RenderCursor::LoadingNode(_))),
            "no loading node must appear for a Failed object"
        );
    }

    #[test]
    fn enter_on_failed_collection_entry_is_noop() {
        use hprof_engine::{CollectionPage, EntryInfo, FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
            99,
            vec![FieldInfo {
                name: "items".to_string(),
                value: FieldValue::ObjectRef {
                    id: 200,
                    class_name: "ArrayList".to_string(),
                    entry_count: Some(1),
                    inline_value: None,
                },
            }],
        );
        let entry_obj_id = 300u64;
        let eager_page = CollectionPage {
            entries: vec![EntryInfo {
                index: 0,
                key: None,
                value: FieldValue::ObjectRef {
                    id: entry_obj_id,
                    class_name: "String".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
            total_count: 1,
            offset: 0,
            has_more: false,
        };
        state
            .expansion
            .expansion_phases
            .insert(path_field(10, 0, &[0]), ExpansionPhase::Expanded);
        state.expansion.collection_chunks.insert(
            200,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(eager_page),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        let entry_path = path_coll_entry(10, 0, &[0], 200, 0);
        state.set_expansion_failed(&entry_path, entry_obj_id, "not found".to_string());
        assert_eq!(
            state.expansion_state_for_path(&entry_path),
            ExpansionPhase::Failed,
        );
        let flat = state.flat_items();
        assert!(
            flat.iter().any(|c| {
                if let RenderCursor::At(p) = c {
                    matches!(
                        p.segments().last(),
                        Some(PathSegment::CollectionEntry(_, EntryIdx(0)))
                    )
                } else {
                    false
                }
            }),
            "collection entry must remain in flat_items: {flat:?}"
        );
    }

    #[test]
    fn failed_collection_entry_obj_no_phantom_cursor() {
        use hprof_engine::{CollectionPage, EntryInfo, FieldInfo, FieldValue};
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
            99,
            vec![FieldInfo {
                name: "items".to_string(),
                value: FieldValue::ObjectRef {
                    id: 200,
                    class_name: "ArrayList".to_string(),
                    entry_count: Some(1),
                    inline_value: None,
                },
            }],
        );
        let eager_page = CollectionPage {
            entries: vec![EntryInfo {
                index: 0,
                key: None,
                value: FieldValue::ObjectRef {
                    id: 300,
                    class_name: "String".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
            total_count: 1,
            offset: 0,
            has_more: false,
        };
        state
            .expansion
            .expansion_phases
            .insert(path_field(10, 0, &[0]), ExpansionPhase::Expanded);
        state.expansion.collection_chunks.insert(
            200,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(eager_page),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        let entry_path = path_coll_entry(10, 0, &[0], 200, 0);
        state.set_expansion_failed(&entry_path, 300, "not found".to_string());
        assert_eq!(
            state.flat_items().len(),
            state.build_items().len(),
            "phantom cursor must not be emitted for Failed"
        );
        state.move_down(); // → Var
        state.move_down(); // → ObjField[0]
        state.move_down(); // → CollEntry{0}
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if matches!(p.segments().last(), Some(PathSegment::CollectionEntry(_, EntryIdx(0))))),
            "expected CollectionEntry, got {:?}",
            state.cursor()
        );
        state.move_down(); // must reach Frame(20)
        assert_eq!(state.cursor(), &rc_frame(20));
    }

    #[test]
    fn failed_var_label_uses_stored_error_message() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        state.set_expansion_failed(&path_field(10, 0, &[]), 99, "boom".to_string());
        let items = state.build_items();
        assert_eq!(
            items.len(),
            state.flat_items().len(),
            "build_items().len() must equal flat_items().len() (AC5)"
        );
        let text = item_text(items[1].clone());
        assert!(
            text.contains("! "),
            "var must show '! ' prefix, got: {text:?}"
        );
        assert!(
            text.contains("boom"),
            "var must contain stored error, got: {text:?}"
        );
    }

    #[test]
    fn failed_var_style_is_error_indicator() {
        use ratatui::style::Color;
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 99)];
        state.toggle_expand(10, vars);
        state.set_expansion_failed(&path_field(10, 0, &[]), 99, "err".to_string());
        let items = state.build_items();
        let fg = rendered_fg_at(items[1].clone(), 4);
        assert_eq!(fg, Color::Red, "Failed var value must have Red fg");
    }

    #[test]
    fn flat_items_build_items_equal_length_invariant() {
        use hprof_engine::{FieldInfo, FieldValue};
        {
            let state = StackState::new(vec![make_frame(1)]);
            assert_eq!(
                state.flat_items().len(),
                state.build_items().len(),
                "(b) collapsed"
            );
        }
        {
            let frames = vec![make_frame(10)];
            let mut state = StackState::new(frames);
            let vars = vec![make_var_object_ref(0, 99)];
            state.toggle_expand(10, vars);
            state.set_expansion_failed(&path_field(10, 0, &[]), 99, "err".to_string());
            assert_eq!(
                state.flat_items().len(),
                state.build_items().len(),
                "(c) var Failed"
            );
        }
        {
            let frames = vec![make_frame(10)];
            let mut state = StackState::new(frames);
            let vars = vec![make_var_object_ref(0, 99)];
            state.toggle_expand(10, vars);
            state.set_expansion_done_at_path(
                &path_field(10, 0, &[]),
                99,
                vec![FieldInfo {
                    name: "x".to_string(),
                    value: FieldValue::Int(1),
                }],
            );
            assert_eq!(
                state.flat_items().len(),
                state.build_items().len(),
                "(d) expanded"
            );
        }
        {
            let frames = vec![make_frame(10), make_frame(20)];
            let mut state = StackState::new(frames);
            let vars = vec![make_var_object_ref(0, 100)];
            state.toggle_expand(10, vars);
            let nested_id = 200u64;
            state.set_expansion_done_at_path(
                &path_field(10, 0, &[]),
                100,
                vec![FieldInfo {
                    name: "child".to_string(),
                    value: FieldValue::ObjectRef {
                        id: nested_id,
                        class_name: "Foo".to_string(),
                        entry_count: None,
                        inline_value: None,
                    },
                }],
            );
            state.set_expansion_failed(&path_field(10, 0, &[0]), nested_id, "missing".to_string());
            assert_eq!(
                state.flat_items().len(),
                state.build_items().len(),
                "(f) nested Failed"
            );
        }
        {
            // (g) TUI-19: a chain alternating a plain object (one field
            // pointing at a one-entry collection) and that collection's
            // entry (pointing at the next round's object), deep enough
            // to exceed 18 path segments. Before the depth-guard fix,
            // `append_fields_expanded`/`append_collection_items_inner`
            // counted only object-field hops in a `depth: usize`
            // counter that never incremented while crossing a
            // collection, so the render traversal kept recursing well
            // past where the cursor traversal's
            // `segments().len() >= 18` guard truncates it.
            let frames = vec![make_frame(10)];
            let mut state = StackState::new(frames);
            let root_id = 1000u64;
            state.toggle_expand(10, vec![make_var_object_ref(0, root_id)]);

            let rounds = 12;
            let mut obj_id = root_id;
            let mut anchor_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
            for i in 0..rounds {
                let coll_id = 2000 + i as u64 * 2;
                let next_obj_id = 2001 + i as u64 * 2;
                state.set_expansion_done_at_path(
                    &anchor_path,
                    obj_id,
                    vec![FieldInfo {
                        name: "items".to_string(),
                        value: FieldValue::ObjectRef {
                            id: coll_id,
                            class_name: "java.util.ArrayList".to_string(),
                            entry_count: Some(1),
                            inline_value: None,
                        },
                    }],
                );
                let field_path = NavigationPathBuilder::extend(anchor_path.clone())
                    .field(FieldIdx(0))
                    .build();
                state
                    .expansion
                    .expansion_phases
                    .insert(field_path.clone(), ExpansionPhase::Expanded);
                state.expansion.collection_chunks.insert(
                    coll_id,
                    CollectionChunks {
                        total_count: 1,
                        eager_page: Some(CollectionPage {
                            entries: vec![hprof_engine::EntryInfo {
                                index: 0,
                                key: None,
                                value: FieldValue::ObjectRef {
                                    id: next_obj_id,
                                    class_name: "Node".to_string(),
                                    entry_count: None,
                                    inline_value: None,
                                },
                            }],
                            total_count: 1,
                            offset: 0,
                            has_more: false,
                        }),
                        chunk_pages: std::collections::HashMap::new(),
                    },
                );
                anchor_path = NavigationPathBuilder::extend(field_path)
                    .collection_entry(CollectionId(coll_id), EntryIdx(0))
                    .build();
                obj_id = next_obj_id;
            }
            assert_eq!(
                state.flat_items().len(),
                state.build_items().len(),
                "(g) deep nested collection/object chain must truncate identically"
            );
        }
    }
}

/// Task 1.4: deterministic adversarial-tree alignment matrix (TUI-04/05/18/19).
///
/// Each `st_*` helper builds a `StackState` shaped to stress one traversal
/// edge case. The oracle is `flat_items().len() == build_items().len()` for
/// every shape — this locks in the walker-unification invariant that
/// Phases 2-5 of the L4 chantier rely on before touching the traversal code.
mod alignment_matrix_tests {
    use super::*;
    use hprof_engine::EntryInfo;

    fn st_collapsed() -> StackState {
        StackState::new(vec![make_frame(1)])
    }

    fn st_zero_field() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        state.toggle_expand(10, vec![make_var_object_ref(0, 99)]);
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 99, vec![]);
        state
    }

    fn st_zero_field_static() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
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
        state
    }

    fn st_self_ref() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        state.toggle_expand(10, vec![make_var_object_ref(0, 100)]);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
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
        state
    }

    fn st_indirect_cycle() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        state.toggle_expand(10, vec![make_var_object_ref(0, 100)]);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
            100,
            vec![FieldInfo {
                name: "child".to_string(),
                value: FieldValue::ObjectRef {
                    id: 200,
                    class_name: "B".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[0]),
            200,
            vec![FieldInfo {
                name: "parent".to_string(),
                value: FieldValue::ObjectRef {
                    id: 100,
                    class_name: "A".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        state
    }

    /// A chain alternating a plain object (one field pointing at a
    /// one-entry collection) and that collection's entry (pointing at the
    /// next round's object), deep enough to exceed 18 path segments.
    fn st_nested_collections_20() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        let root_id = 1000u64;
        state.toggle_expand(10, vec![make_var_object_ref(0, root_id)]);

        let rounds = 12;
        let mut obj_id = root_id;
        let mut anchor_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        for i in 0..rounds {
            let coll_id = 2000 + i as u64 * 2;
            let next_obj_id = 2001 + i as u64 * 2;
            state.set_expansion_done_at_path(
                &anchor_path,
                obj_id,
                vec![FieldInfo {
                    name: "items".to_string(),
                    value: FieldValue::ObjectRef {
                        id: coll_id,
                        class_name: "java.util.ArrayList".to_string(),
                        entry_count: Some(1),
                        inline_value: None,
                    },
                }],
            );
            let field_path = NavigationPathBuilder::extend(anchor_path.clone())
                .field(FieldIdx(0))
                .build();
            state
                .expansion
                .expansion_phases
                .insert(field_path.clone(), ExpansionPhase::Expanded);
            state.expansion.collection_chunks.insert(
                coll_id,
                CollectionChunks {
                    total_count: 1,
                    eager_page: Some(CollectionPage {
                        entries: vec![EntryInfo {
                            index: 0,
                            key: None,
                            value: FieldValue::ObjectRef {
                                id: next_obj_id,
                                class_name: "Node".to_string(),
                                entry_count: None,
                                inline_value: None,
                            },
                        }],
                        total_count: 1,
                        offset: 0,
                        has_more: false,
                    }),
                    chunk_pages: std::collections::HashMap::new(),
                },
            );
            anchor_path = NavigationPathBuilder::extend(field_path)
                .collection_entry(CollectionId(coll_id), EntryIdx(0))
                .build();
            obj_id = next_obj_id;
        }
        state
    }

    /// TUI-19 follow-up: a chain of DISTINCT nested collections with NO
    /// intervening plain-object hop — each entry points directly at a
    /// fresh collection id, so the `visited_collections` cycle guard in
    /// `emit_collection_children_inner` never fires (all ids are unique).
    /// Only a path-length guard can stop this from outrunning the
    /// render-side truncation at `MAX_PATH_SEGMENTS` (18).
    fn st_pure_nested_collections_20() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        let root_coll_id = 5000u64;
        state.toggle_expand(
            10,
            vec![VariableInfo {
                index: 0,
                value: VariableValue::ObjectRef {
                    id: root_coll_id,
                    class_name: "java.util.ArrayList".to_string(),
                    entry_count: Some(1),
                },
            }],
        );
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
            state.expansion.collection_chunks.insert(
                coll_id,
                CollectionChunks {
                    total_count: 1,
                    eager_page: Some(CollectionPage {
                        entries: vec![EntryInfo {
                            index: 0,
                            key: None,
                            value: FieldValue::ObjectRef {
                                id: next_coll_id,
                                class_name: "java.util.ArrayList".to_string(),
                                entry_count: Some(1),
                                inline_value: None,
                            },
                        }],
                        total_count: 1,
                        offset: 0,
                        has_more: false,
                    }),
                    chunk_pages: std::collections::HashMap::new(),
                },
            );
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
        state
    }

    fn st_coll_zero_field() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        state.toggle_expand(10, vec![make_var_object_ref(0, 99)]);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
            99,
            vec![FieldInfo {
                name: "items".to_string(),
                value: FieldValue::ObjectRef {
                    id: 200,
                    class_name: "java.util.ArrayList".to_string(),
                    entry_count: Some(1),
                    inline_value: None,
                },
            }],
        );
        state
            .expansion
            .expansion_phases
            .insert(path_field(10, 0, &[0]), ExpansionPhase::Expanded);
        state.expansion.collection_chunks.insert(
            200,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 700,
                            class_name: "Node".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        state.set_expansion_done_at_path(&path_coll_entry(10, 0, &[0], 200, 0), 700, vec![]);
        state
    }

    fn st_static_overflow() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        state.toggle_expand(10, vec![make_var_object_ref(0, 0xB00)]);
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
        state
    }

    fn st_loading() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        state.toggle_expand(10, vec![make_var_object_ref(0, 42)]);
        state.set_expansion_loading(&path_field(10, 0, &[]));
        state
    }

    fn st_failed() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        state.toggle_expand(10, vec![make_var_object_ref(0, 99)]);
        state.set_expansion_failed(&path_field(10, 0, &[]), 99, "boom".to_string());
        state
    }

    fn st_no_locals() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        state.toggle_expand(10, vec![]);
        state
    }

    /// R4: fields that would be hidden in a favorites snapshot (see
    /// `HideKey` in `favorites.rs`) but `StackState`/Live has no
    /// `hidden_fields` concept at all — `build_items_with_object_ids`
    /// always passes `hidden_fields: None` to `render_variable_tree`.
    /// This locks in the contract: hiding is Snapshot-only, so Live
    /// alignment must hold regardless of any hide state on the object.
    fn st_hidden_fields() -> StackState {
        let mut state = StackState::new(vec![make_frame(10)]);
        state.toggle_expand(10, vec![make_var_object_ref(0, 99)]);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
            99,
            vec![
                FieldInfo {
                    name: "a".to_string(),
                    value: FieldValue::Int(1),
                },
                FieldInfo {
                    name: "b".to_string(),
                    value: FieldValue::Int(2),
                },
                FieldInfo {
                    name: "secret1".to_string(),
                    value: FieldValue::Int(3),
                },
                FieldInfo {
                    name: "secret2".to_string(),
                    value: FieldValue::Int(4),
                },
            ],
        );
        state
    }

    #[test]
    fn tree_traversals_align_on_adversarial_shapes() {
        let cases: Vec<(&str, StackState)> = vec![
            ("collapsed", st_collapsed()),
            ("zero_field_object", st_zero_field()),
            ("zero_field_static", st_zero_field_static()),
            ("self_ref_cycle", st_self_ref()),
            ("indirect_cycle", st_indirect_cycle()),
            ("nested_collections_depth_20", st_nested_collections_20()),
            (
                "pure_nested_collections_depth_20",
                st_pure_nested_collections_20(),
            ),
            ("collection_of_zero_field_objects", st_coll_zero_field()),
            ("static_overflow", st_static_overflow()),
            ("loading_object", st_loading()),
            ("failed_object", st_failed()),
            ("empty_frame_no_locals", st_no_locals()),
            // R4: object with hidden fields — Live must ignore `hidden`
            // entirely (see `st_hidden_fields` doc comment).
            ("object_with_hidden_fields_live", st_hidden_fields()),
        ];
        for (label, state) in &cases {
            assert_eq!(
                state.flat_items().len(),
                state.build_items().len(),
                "live cursor/render length mismatch: {label}"
            );
        }
    }

    /// R2 — the §5-L4 pixel-level net. The length oracle above counts rows;
    /// it never proves the *highlighted* row lands on the right line, which
    /// is TUI-18's user-visible manifestation. `StackView` is the only
    /// widget rendered to a `TestBackend` buffer, so these tests catch a
    /// one-line highlight offset that a pure length check would miss.
    mod buffer_tests {
        use super::*;
        use ratatui::style::Modifier;
        use ratatui::{Terminal, backend::TestBackend};

        fn render_stack_view(
            f: &mut ratatui::Frame,
            area: ratatui::layout::Rect,
            state: &mut StackState,
        ) {
            f.render_stateful_widget(
                StackView {
                    focused: true,
                    show_object_ids: false,
                },
                area,
                state,
            );
        }

        /// Scans the buffer for the row carrying the `List` selection style
        /// (`THEME.selection_bg` = `Modifier::REVERSED`) and returns its y.
        fn highlighted_line_index(buf: &ratatui::buffer::Buffer) -> u16 {
            let area = buf.area;
            for y in area.top()..area.bottom() {
                for x in area.left()..area.right() {
                    if let Some(cell) = buf.cell((x, y))
                        && cell.modifier.contains(Modifier::REVERSED)
                    {
                        return y;
                    }
                }
            }
            panic!("no highlighted row found in buffer");
        }

        fn line_text(buf: &ratatui::buffer::Buffer, y: u16) -> String {
            let area = buf.area;
            (area.left()..area.right())
                .filter_map(|x| buf.cell((x, y)))
                .map(|c| c.symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        }

        #[test]
        fn stackview_buffer_highlights_no_fields_row_without_offset() {
            // 0-field expanded object, cursor moved onto the "(no fields)" InfoRow.
            let mut state = st_zero_field();
            state.move_down(); // Frame(10) -> Var(10,0)
            state.move_down(); // Var(10,0) -> InfoRow "(no fields)"
            let backend = TestBackend::new(40, 10);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| render_stack_view(f, f.area(), &mut state))
                .unwrap();
            let buf = terminal.backend().buffer();
            // The highlighted line must be the "(no fields)" row, and the row
            // BELOW it must be the next real line (not shifted up by a
            // missing cursor row).
            let hl = highlighted_line_index(buf);
            assert!(
                line_text(buf, hl).contains("(no fields)"),
                "highlight must sit on (no fields), got: {:?}",
                line_text(buf, hl)
            );
        }

        #[test]
        fn stackview_buffer_highlights_deep_truncated_row_without_offset() {
            // Deep truncated tree (past 18 segments): walk the cursor to the
            // last reachable interactive row, then verify the buffer's
            // highlighted row is at the same offset as that row's index in
            // `flat_items()` (no cumulative drift from the truncation).
            let mut state = st_nested_collections_20();
            for _ in 0..500 {
                state.move_down();
            }
            let cursor = state.cursor().clone();
            let backend = TestBackend::new(60, 30);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| render_stack_view(f, f.area(), &mut state))
                .unwrap();
            let buf = terminal.backend().buffer();
            let hl = highlighted_line_index(buf);
            let flat = state.flat_items();
            let cursor_idx = flat.iter().position(|c| c == &cursor).unwrap();
            assert_eq!(
                usize::from(hl) - 1, // minus the top border row
                cursor_idx,
                "highlighted buffer row must match cursor's flat_items index"
            );
        }
    }
}

/// Cyclic reference detection, recursive collapse guards, and diamond patterns.
mod cycle_tests {
    use super::*;

    // --- Cyclic reference detection tests ---

    #[test]
    fn flat_items_self_ref_emits_cyclic_node() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields = vec![FieldInfo {
            name: "self".to_string(),
            value: FieldValue::ObjectRef {
                id: 100,
                class_name: "Node".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields);
        let flat = state.flat_items();
        let cyclic_count = flat
            .iter()
            .filter(|c| matches!(c, RenderCursor::CyclicNode(_)))
            .count();
        assert_eq!(cyclic_count, 1);
        let deep_fields = flat
            .iter()
            .filter(|c| {
                if let RenderCursor::At(p) = c {
                    let segs = p.segments();
                    segs.len() > 3 && segs[2..].iter().all(|s| matches!(s, PathSegment::Field(_)))
                } else {
                    false
                }
            })
            .count();
        assert_eq!(deep_fields, 0, "no recursive fields beyond depth 1");
    }

    #[test]
    fn flat_items_multi_self_ref_emits_two_cyclic_nodes() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields = vec![
            FieldInfo {
                name: "left".to_string(),
                value: FieldValue::ObjectRef {
                    id: 100,
                    class_name: "Node".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "right".to_string(),
                value: FieldValue::ObjectRef {
                    id: 100,
                    class_name: "Node".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
        ];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields);
        let flat = state.flat_items();
        let cyclic_count = flat
            .iter()
            .filter(|c| matches!(c, RenderCursor::CyclicNode(_)))
            .count();
        assert_eq!(cyclic_count, 2);
    }

    #[test]
    fn build_items_self_ref_renders_self_ref_marker() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields = vec![FieldInfo {
            name: "me".to_string(),
            value: FieldValue::ObjectRef {
                id: 100,
                class_name: "java.lang.Thread".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields);
        let items = state.build_items();
        let text = item_text(items[2].clone());
        assert!(text.contains("\u{21BB}"), "must contain ↻, got: {text:?}");
        assert!(
            text.contains("[self-ref]"),
            "must contain [self-ref], got: {text:?}"
        );
        assert!(
            text.contains("Thread"),
            "must show short class name, got: {text:?}"
        );
        assert!(
            !text.contains("java.lang.Thread"),
            "must NOT show FQCN, got: {text:?}"
        );
    }

    #[test]
    fn flat_items_indirect_cycle_emits_cyclic_node() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields_a = vec![FieldInfo {
            name: "child".to_string(),
            value: FieldValue::ObjectRef {
                id: 200,
                class_name: "B".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields_a);
        let fields_b = vec![FieldInfo {
            name: "parent".to_string(),
            value: FieldValue::ObjectRef {
                id: 100,
                class_name: "A".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[0]), 200, fields_b);
        let flat = state.flat_items();
        let cyclic_count = flat
            .iter()
            .filter(|c| matches!(c, RenderCursor::CyclicNode(_)))
            .count();
        assert_eq!(cyclic_count, 1, "B's back-ref to A should be cyclic");
        let max_depth = flat
            .iter()
            .filter_map(|c| match c {
                RenderCursor::At(p) | RenderCursor::CyclicNode(p) => {
                    let field_segs = p.segments().iter().skip(2).count();
                    Some(field_segs)
                }
                _ => None,
            })
            .max()
            .unwrap_or(0);
        assert!(max_depth <= 3, "no deep recursion, max depth: {max_depth}");
    }

    #[test]
    fn build_items_indirect_cycle_renders_cyclic_marker() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields_a = vec![FieldInfo {
            name: "child".to_string(),
            value: FieldValue::ObjectRef {
                id: 200,
                class_name: "B".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields_a);
        let fields_b = vec![FieldInfo {
            name: "parent".to_string(),
            value: FieldValue::ObjectRef {
                id: 100,
                class_name: "A".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[0]), 200, fields_b);
        let items = state.build_items();
        let all_text: Vec<String> = items.into_iter().map(item_text).collect();
        let cyclic_line = all_text.iter().find(|t| t.contains("[cyclic]"));
        assert!(
            cyclic_line.is_some(),
            "must have [cyclic] marker, items: {all_text:?}"
        );
        let line = cyclic_line.unwrap();
        assert!(line.contains("\u{21BB}"), "must contain ↻, got: {line:?}");
        assert!(
            !line.contains("[self-ref]"),
            "indirect cycle must NOT show [self-ref]"
        );
    }

    #[test]
    fn move_down_up_across_cyclic_node() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields = vec![
            FieldInfo {
                name: "a".to_string(),
                value: FieldValue::Int(1),
            },
            FieldInfo {
                name: "b".to_string(),
                value: FieldValue::ObjectRef {
                    id: 100,
                    class_name: "Node".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "c".to_string(),
                value: FieldValue::Int(3),
            },
        ];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields);
        state.move_down(); // Frame → Var
        state.move_down(); // Var → Field[0]
        assert_eq!(state.cursor(), &rc_field(10, 0, &[0]));
        state.move_down(); // Field[0] → CyclicNode[1]
        assert_eq!(state.cursor(), &rc_cyclic(10, 0, &[1]));
        state.move_down(); // CyclicNode[1] → Field[2]
        assert_eq!(state.cursor(), &rc_field(10, 0, &[2]));
        state.move_up(); // Field[2] → CyclicNode[1]
        assert_eq!(state.cursor(), &rc_cyclic(10, 0, &[1]));
        state.move_up(); // CyclicNode[1] → Field[0]
        assert_eq!(state.cursor(), &rc_field(10, 0, &[0]));
    }

    #[test]
    fn flat_items_acyclic_tree_no_cyclic_nodes() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields_a = vec![FieldInfo {
            name: "b".to_string(),
            value: FieldValue::ObjectRef {
                id: 200,
                class_name: "B".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields_a);
        let fields_b = vec![FieldInfo {
            name: "c".to_string(),
            value: FieldValue::ObjectRef {
                id: 300,
                class_name: "C".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[0]), 200, fields_b);
        let fields_c = vec![FieldInfo {
            name: "val".to_string(),
            value: FieldValue::Int(42),
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[0, 0]), 300, fields_c);
        let flat = state.flat_items();
        let cyclic_count = flat
            .iter()
            .filter(|c| matches!(c, RenderCursor::CyclicNode(_)))
            .count();
        assert_eq!(cyclic_count, 0, "acyclic tree must have zero cyclic nodes");
        assert!(flat.contains(&rc_field(10, 0, &[0])));
        assert!(flat.contains(&rc_field(10, 0, &[0, 0])));
        assert!(flat.contains(&rc_field(10, 0, &[0, 0, 0])));
    }

    #[test]
    fn flat_items_diamond_shared_object_no_false_positive() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields_a = vec![
            FieldInfo {
                name: "left".to_string(),
                value: FieldValue::ObjectRef {
                    id: 300,
                    class_name: "C".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "right".to_string(),
                value: FieldValue::ObjectRef {
                    id: 300,
                    class_name: "C".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
        ];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 100, fields_a);
        let fields_c = vec![FieldInfo {
            name: "val".to_string(),
            value: FieldValue::Int(42),
        }];
        // Expand 300 at the "left" path.
        state.set_expansion_done_at_path(&path_field(10, 0, &[0]), 300, fields_c);
        // Also expand 300 at the "right" path — path-based
        // expansion requires each location independently.
        state
            .expansion
            .expansion_phases
            .insert(path_field(10, 0, &[1]), ExpansionPhase::Expanded);
        let flat = state.flat_items();
        let cyclic_count = flat
            .iter()
            .filter(|c| matches!(c, RenderCursor::CyclicNode(_)))
            .count();
        assert_eq!(
            cyclic_count, 0,
            "diamond/shared object must not be a false positive"
        );
        assert!(flat.contains(&rc_field(10, 0, &[0, 0])));
        assert!(flat.contains(&rc_field(10, 0, &[1, 0])));
    }

    // --- Task 7.4: recursive collapse tests ---

    #[test]
    fn collapse_object_recursive_removes_nested_expanded_child() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let fields_100 = vec![FieldInfo {
            name: "child".to_string(),
            value: FieldValue::ObjectRef {
                id: 200,
                class_name: "Foo".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        let path_100 = path_field(10, 0, &[]);
        let path_200 = path_field(10, 0, &[0]);
        state.set_expansion_done_at_path(&path_100, 100, fields_100);
        let fields_200 = vec![FieldInfo {
            name: "val".to_string(),
            value: FieldValue::Int(1),
        }];
        state.set_expansion_done_at_path(&path_200, 200, fields_200);
        assert_eq!(
            state.expansion_state_for_path(&path_100),
            ExpansionPhase::Expanded,
        );
        assert_eq!(
            state.expansion_state_for_path(&path_200),
            ExpansionPhase::Expanded,
        );
        state.collapse_object_recursive(&path_100);
        assert_eq!(
            state.expansion_state_for_path(&path_100),
            ExpansionPhase::Collapsed,
        );
        assert_eq!(
            state.expansion_state_for_path(&path_200),
            ExpansionPhase::Collapsed,
        );
    }

    #[test]
    fn collapse_object_recursive_cycle_guard_does_not_infinite_loop() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let fields_100 = vec![FieldInfo {
            name: "c".to_string(),
            value: FieldValue::ObjectRef {
                id: 200,
                class_name: "A".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        let path_100 = path_field(10, 0, &[]);
        let path_200 = path_field(10, 0, &[0]);
        state.set_expansion_done_at_path(&path_100, 100, fields_100);
        let fields_200 = vec![FieldInfo {
            name: "c".to_string(),
            value: FieldValue::ObjectRef {
                id: 100,
                class_name: "B".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_200, 200, fields_200);
        state.collapse_object_recursive(&path_100);
        assert_eq!(
            state.expansion_state_for_path(&path_100),
            ExpansionPhase::Collapsed,
        );
        assert_eq!(
            state.expansion_state_for_path(&path_200),
            ExpansionPhase::Collapsed,
        );
    }

    // --- Task 8.2: frame collapse clears nested expansion ---

    #[test]
    fn toggle_expand_collapse_frame_clears_nested_object_phases() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 100)];
        state.toggle_expand(10, vars);
        let fields_100 = vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(1),
        }];
        let var_path = path_field(10, 0, &[]);
        state.set_expansion_done_at_path(&var_path, 100, fields_100);
        assert_eq!(
            state.expansion_state_for_path(&var_path),
            ExpansionPhase::Expanded,
        );
        state.toggle_expand(10, vec![]);
        assert!(state.expansion.expansion_phases.is_empty());
    }

    #[test]
    fn collapse_cyclic_child_resyncs_cursor_to_var() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 1000)];
        state.toggle_expand(10, vars);
        let thread_fields = vec![FieldInfo {
            name: "parkBlocker".to_string(),
            value: FieldValue::ObjectRef {
                id: 2000,
                class_name: "Coroutine".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[]), 1000, thread_fields);
        let coroutine_fields = vec![FieldInfo {
            name: "blockedThread".to_string(),
            value: FieldValue::ObjectRef {
                id: 1000,
                class_name: "Thread".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_field(10, 0, &[0]), 2000, coroutine_fields);
        state.set_cursor(rc_field(10, 0, &[0]));
        state.collapse_object_recursive(&path_field(10, 0, &[0]));
        let flat = state.flat_items();
        assert!(
            flat.contains(state.cursor()),
            "cursor must be in flat_items after collapse, got: {:?}",
            state.cursor(),
        );
        // With path-based collapse, the parent's field row
        // (parkBlocker) still exists — cursor stays on the
        // now-collapsed field (3 segments).
        assert!(
            matches!(
                state.cursor(),
                RenderCursor::At(p) if p.segments().len() == 3
            ),
            "cursor should stay on collapsed field, got: {:?}",
            state.cursor(),
        );
        state.move_down();
        assert_ne!(
            state.cursor(),
            &rc_field(10, 0, &[0]),
            "move_down must move away from field"
        );
    }

    #[test]
    fn collapse_nested_non_recursive_preserves_parent() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 1000)];
        state.toggle_expand(10, vars);
        let thread_fields = vec![FieldInfo {
            name: "parkBlocker".to_string(),
            value: FieldValue::ObjectRef {
                id: 2000,
                class_name: "Coroutine".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        let path_1000 = path_field(10, 0, &[]);
        let path_2000 = path_field(10, 0, &[0]);
        state.set_expansion_done_at_path(&path_1000, 1000, thread_fields);
        let coroutine_fields = vec![FieldInfo {
            name: "blockedThread".to_string(),
            value: FieldValue::ObjectRef {
                id: 1000,
                class_name: "Thread".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }];
        state.set_expansion_done_at_path(&path_2000, 2000, coroutine_fields);
        state.set_cursor(rc_field(10, 0, &[0]));
        state.collapse_object(&path_2000);
        assert_eq!(
            state.expansion_state_for_path(&path_1000),
            ExpansionPhase::Expanded,
            "parent must remain expanded"
        );
        assert_eq!(
            state.expansion_state_for_path(&path_2000),
            ExpansionPhase::Collapsed,
        );
        let flat = state.flat_items();
        assert!(flat.contains(state.cursor()), "cursor must still be valid");
        assert_eq!(state.cursor(), &rc_field(10, 0, &[0]));
    }
}

/// Collection chunk pagination ranges and page up/down cursor jumps.
mod chunk_ranges_tests {
    use super::*;

    #[test]
    fn chunk_ranges_total_50_no_sections() {
        let ranges = compute_chunk_ranges(50);
        assert!(ranges.is_empty());
    }

    #[test]
    fn chunk_ranges_total_100_no_sections() {
        let ranges = compute_chunk_ranges(100);
        assert!(ranges.is_empty());
    }

    #[test]
    fn chunk_ranges_total_150() {
        let ranges = compute_chunk_ranges(150);
        assert_eq!(ranges, vec![(100, 50)]);
    }

    #[test]
    fn chunk_ranges_total_500() {
        let ranges = compute_chunk_ranges(500);
        assert_eq!(
            ranges,
            vec![(100, 100), (200, 100), (300, 100), (400, 100),]
        );
    }

    #[test]
    fn chunk_ranges_total_1000() {
        let ranges = compute_chunk_ranges(1000);
        assert_eq!(ranges.len(), 9);
        assert_eq!(ranges[0], (100, 100));
        assert_eq!(ranges[8], (900, 100));
    }

    #[test]
    fn chunk_ranges_total_3000() {
        let ranges = compute_chunk_ranges(3000);
        assert_eq!(ranges.len(), 11);
        assert_eq!(ranges[0], (100, 100));
        assert_eq!(ranges[8], (900, 100));
        assert_eq!(ranges[9], (1000, 1000));
        assert_eq!(ranges[10], (2000, 1000));
    }

    #[test]
    fn chunk_ranges_total_2348() {
        let ranges = compute_chunk_ranges(2348);
        assert_eq!(ranges.len(), 11);
        assert_eq!(ranges[9], (1000, 1000));
        assert_eq!(ranges[10], (2000, 348));
    }

    // --- Page navigation tests (frames 1..=30, index N → frame_id N+1) ---

    #[test]
    fn page_down_jumps_by_visible_height() {
        let frames: Vec<_> = (1..=30).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.set_visible_height(20);
        for _ in 0..5 {
            state.move_down();
        }
        assert_eq!(state.cursor(), &rc_frame(6));
        state.move_page_down();
        assert_eq!(state.cursor(), &rc_frame(26));
    }

    #[test]
    fn page_up_jumps_by_visible_height() {
        let frames: Vec<_> = (1..=30).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.set_visible_height(20);
        for _ in 0..25 {
            state.move_down();
        }
        assert_eq!(state.cursor(), &rc_frame(26));
        state.move_page_up();
        assert_eq!(state.cursor(), &rc_frame(6));
    }

    #[test]
    fn page_down_clamps_to_last_item() {
        let frames: Vec<_> = (1..=10).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.set_visible_height(20);
        state.move_page_down();
        assert_eq!(state.cursor(), &rc_frame(10));
    }

    #[test]
    fn page_up_clamps_to_first_item() {
        let frames: Vec<_> = (1..=10).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.set_visible_height(20);
        for _ in 0..3 {
            state.move_down();
        }
        state.move_page_up();
        assert_eq!(state.cursor(), &rc_frame(1));
    }
}

/// Field value display style selection by value type.
mod value_style_tests {
    use super::*;

    #[test]
    fn value_style_null_returns_null_value() {
        assert_eq!(field_value_style(&FieldValue::Null), THEME.null_value);
    }

    #[test]
    fn value_style_int_returns_primitive_value() {
        assert_eq!(
            field_value_style(&FieldValue::Int(42)),
            THEME.primitive_value
        );
    }

    #[test]
    fn value_style_bool_returns_primitive_value() {
        assert_eq!(
            field_value_style(&FieldValue::Bool(true)),
            THEME.primitive_value
        );
    }

    #[test]
    fn value_style_char_returns_string_value() {
        assert_eq!(
            field_value_style(&FieldValue::Char('x')),
            THEME.string_value
        );
    }

    #[test]
    fn value_style_object_ref_with_inline_value_returns_string_value() {
        let v = FieldValue::ObjectRef {
            id: 1,
            class_name: "java.lang.String".to_string(),
            entry_count: None,
            inline_value: Some("hello".to_string()),
        };
        assert_eq!(field_value_style(&v), THEME.string_value);
    }

    #[test]
    fn value_style_object_ref_without_inline_returns_default() {
        let v = FieldValue::ObjectRef {
            id: 1,
            class_name: "java.util.HashMap".to_string(),
            entry_count: None,
            inline_value: None,
        };
        assert_eq!(field_value_style(&v), ratatui::style::Style::new());
    }
}

/// Collection entry navigation, entry counts, and nested array rendering.
mod collection_tests {
    use super::*;

    fn setup_collection_entry_self_ref_state() -> StackState {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var_object_ref(0, 99)]);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
            99,
            vec![FieldInfo {
                name: "items".to_string(),
                value: FieldValue::ObjectRef {
                    id: 200,
                    class_name: "java.util.ArrayList".to_string(),
                    entry_count: Some(1),
                    inline_value: None,
                },
            }],
        );
        // collection 200 is at field[0] of var[0] (frame 10)
        state
            .expansion
            .expansion_phases
            .insert(path_field(10, 0, &[0]), ExpansionPhase::Expanded);
        state.expansion.collection_chunks.insert(
            200,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 700,
                            class_name: "Node".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        state.set_expansion_done_at_path(
            &path_coll_entry(10, 0, &[0], 200, 0),
            700,
            vec![FieldInfo {
                name: "self".to_string(),
                value: FieldValue::ObjectRef {
                    id: 700,
                    class_name: "Node".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        state
    }

    #[test]
    fn flat_items_collection_entry_self_ref_emits_terminal_obj_field_row() {
        let state = setup_collection_entry_self_ref_state();
        let flat = state.flat_items();
        // collection_id=200, entry_index=0, then field[0] is the self-ref
        let marker_rows = flat
            .iter()
            .filter(|c| {
                if let RenderCursor::At(p) = c {
                    let segs = p.segments();
                    segs.iter().any(|s| {
                        matches!(
                            s,
                            PathSegment::CollectionEntry(CollectionId(200), EntryIdx(0))
                        )
                    }) && segs
                        .last()
                        .is_some_and(|s| matches!(s, PathSegment::Field(_)))
                } else {
                    false
                }
            })
            .count();
        assert_eq!(marker_rows, 1, "cyclic entry field must emit one row");
        assert_eq!(state.flat_items().len(), state.build_items().len());
    }

    #[test]
    fn build_items_collection_entry_self_ref_renders_marker() {
        let state = setup_collection_entry_self_ref_state();
        let all_text: Vec<String> = state.build_items().into_iter().map(item_text).collect();
        let marker = all_text
            .iter()
            .find(|t| t.contains("self: ") && t.contains("[self-ref]"));
        assert!(
            marker.is_some(),
            "must render cyclic marker row for collection entry object: {all_text:?}"
        );
        let line = marker.unwrap();
        assert!(line.contains("\u{21BB}"), "must contain ↻, got: {line:?}");
        assert!(
            line.contains("@ 0x2BC"),
            "must include object id, got: {line:?}"
        );
    }

    #[test]
    fn selected_collection_entry_obj_field_ref_id_is_none_for_cyclic_row() {
        let mut state = setup_collection_entry_self_ref_state();
        // collection 200 at field[0] of var[0], entry[0], then obj_field[0]
        state.set_cursor(rc_coll_entry_field(10, 0, &[0], 200, 0, &[0]));
        assert_eq!(state.selected_collection_entry_obj_field_ref_id(), None);
        assert_eq!(
            state.selected_collection_entry_obj_field_collection_info(),
            None
        );
    }

    // --- selected_var_entry_count tests ---

    #[test]
    fn selected_var_entry_count_returns_some_when_on_var_with_entry_count() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![VariableInfo {
            index: 0,
            value: VariableValue::ObjectRef {
                id: 0xA00,
                class_name: "Object[]".to_string(),
                entry_count: Some(42),
            },
        }];
        state.toggle_expand(10, vars);
        state.set_cursor(rc_var(10, 0));
        assert_eq!(state.selected_var_entry_count(), Some(42));
    }

    #[test]
    fn selected_var_entry_count_returns_none_when_on_var_without_entry_count() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![VariableInfo {
            index: 0,
            value: VariableValue::ObjectRef {
                id: 0xA01,
                class_name: "Foo".to_string(),
                entry_count: None,
            },
        }];
        state.toggle_expand(10, vars);
        state.set_cursor(rc_var(10, 0));
        assert_eq!(state.selected_var_entry_count(), None);
    }

    #[test]
    fn selected_var_entry_count_returns_none_when_cursor_not_on_var() {
        let frames = vec![make_frame(10)];
        let state = StackState::new(frames);
        assert_eq!(state.selected_var_entry_count(), None);
    }

    #[test]
    fn object_array_var_has_correct_entry_count_and_object_id() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![VariableInfo {
            index: 0,
            value: VariableValue::ObjectRef {
                id: 0xA00,
                class_name: "Object[]".to_string(),
                entry_count: Some(3),
            },
        }];
        state.toggle_expand(10, vars);
        state.set_cursor(rc_var(10, 0));
        assert_eq!(state.selected_var_entry_count(), Some(3));
        assert_eq!(state.selected_object_id(), Some(0xA00));
    }

    // --- selected_collection_entry_count tests ---

    #[test]
    fn selected_collection_entry_count_returns_some_for_nested_array_entry() {
        // setup rebuilt to a walker-visible tree (Option A, L4 Task 5.2) — the old
        // detached-cursor state is unreachable in production.
        let coll_id = 0xC011u64;
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_collection_var(0, coll_id, 1)]);
        state.expansion.expansion_phases.insert(
            NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build(),
            ExpansionPhase::Expanded,
        );
        state.expansion.collection_chunks.insert(
            coll_id,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 0xBB01,
                            class_name: "Object[]".to_string(),
                            entry_count: Some(3),
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        // cursor: entry 0 of the expanded collection var[0] (a walked row)
        state.set_cursor(rc_coll_entry(10, 0, &[], coll_id, 0));
        assert_eq!(state.selected_collection_entry_count(), Some(3));
    }

    #[test]
    fn selected_collection_entry_count_returns_none_when_entry_not_collection() {
        // setup rebuilt to a walker-visible tree (Option A, L4 Task 5.2) — the old
        // detached-cursor state is unreachable in production.
        let coll_id = 0xC012u64;
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_collection_var(0, coll_id, 1)]);
        state.expansion.expansion_phases.insert(
            NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build(),
            ExpansionPhase::Expanded,
        );
        state.expansion.collection_chunks.insert(
            coll_id,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 0xBB01,
                            class_name: "Foo".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        state.set_cursor(rc_coll_entry(10, 0, &[], coll_id, 0));
        assert_eq!(state.selected_collection_entry_count(), None);
    }

    #[test]
    fn selected_collection_entry_count_returns_none_when_cursor_not_on_entry() {
        let frames = vec![make_frame(10)];
        let state = StackState::new(frames);
        assert_eq!(state.selected_collection_entry_count(), None);
    }

    #[test]
    fn selected_collection_entry_obj_field_collection_info_returns_some_for_array_field() {
        // setup rebuilt to a walker-visible tree (Option A, L4 Task 5.2) — the old
        // detached-cursor state is unreachable in production.
        let coll_id = 0xC100u64;
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_collection_var(0, coll_id, 1)]);
        state.expansion.expansion_phases.insert(
            NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build(),
            ExpansionPhase::Expanded,
        );
        state.expansion.collection_chunks.insert(
            coll_id,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 0x700,
                            class_name: "Node".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        state.set_expansion_done_at_path(
            &path_coll_entry(10, 0, &[], coll_id, 0),
            0x700,
            vec![FieldInfo {
                name: "arr".to_string(),
                value: FieldValue::ObjectRef {
                    id: 0x888,
                    class_name: "Object[]".to_string(),
                    entry_count: Some(3),
                    inline_value: None,
                },
            }],
        );
        state.set_cursor(rc_coll_entry_field(10, 0, &[], coll_id, 0, &[0]));
        assert_eq!(
            state.selected_collection_entry_obj_field_collection_info(),
            Some((0x888, 3))
        );
    }

    #[test]
    fn selected_collection_entry_obj_field_collection_info_returns_none_without_entry_count() {
        // setup rebuilt to a walker-visible tree (Option A, L4 Task 5.2) — the old
        // detached-cursor state is unreachable in production.
        let coll_id = 0xC101u64;
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_collection_var(0, coll_id, 1)]);
        state.expansion.expansion_phases.insert(
            NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build(),
            ExpansionPhase::Expanded,
        );
        state.expansion.collection_chunks.insert(
            coll_id,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 0x701,
                            class_name: "Node".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        state.set_expansion_done_at_path(
            &path_coll_entry(10, 0, &[], coll_id, 0),
            0x701,
            vec![FieldInfo {
                name: "child".to_string(),
                value: FieldValue::ObjectRef {
                    id: 0x889,
                    class_name: "Foo".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        state.set_cursor(rc_coll_entry_field(10, 0, &[], coll_id, 0, &[0]));
        assert_eq!(
            state.selected_collection_entry_obj_field_collection_info(),
            None
        );
    }

    #[test]
    fn flat_items_include_nested_collection_entries_for_multidimensional_arrays() {
        let outer_id = 0xD100u64;
        let inner_id = 0xD101u64;
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(
            10,
            vec![VariableInfo {
                index: 0,
                value: VariableValue::ObjectRef {
                    id: outer_id,
                    class_name: "Object[]".to_string(),
                    entry_count: Some(1),
                },
            }],
        );
        // outer_id is the var itself (collection var), so expansion_phases key = var path
        state.expansion.expansion_phases.insert(
            NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build(),
            ExpansionPhase::Expanded,
        );
        state.expansion.collection_chunks.insert(
            outer_id,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: inner_id,
                            class_name: "Object[]".to_string(),
                            entry_count: Some(2),
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        // inner_id is at entry[0] of outer_id
        state.expansion.expansion_phases.insert(
            path_coll_entry(10, 0, &[], outer_id, 0),
            ExpansionPhase::Expanded,
        );
        state.expansion.collection_chunks.insert(
            inner_id,
            CollectionChunks {
                total_count: 2,
                eager_page: Some(CollectionPage {
                    entries: vec![
                        hprof_engine::EntryInfo {
                            index: 0,
                            key: None,
                            value: FieldValue::Int(1),
                        },
                        hprof_engine::EntryInfo {
                            index: 1,
                            key: None,
                            value: FieldValue::Int(2),
                        },
                    ],
                    total_count: 2,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        let flat = state.flat_items();
        assert!(
            flat.iter().any(|c| {
                if let RenderCursor::At(p) = c {
                    matches!(
                        p.segments().last(),
                        Some(PathSegment::CollectionEntry(CollectionId(oid), EntryIdx(0)))
                        if *oid == outer_id
                    )
                } else {
                    false
                }
            }),
            "outer collection entry must be emitted"
        );
        assert!(
            flat.iter().any(|c| {
                if let RenderCursor::At(p) = c {
                    matches!(
                        p.segments().last(),
                        Some(PathSegment::CollectionEntry(CollectionId(iid), EntryIdx(0)))
                        if *iid == inner_id
                    )
                } else {
                    false
                }
            }),
            "nested collection entry must be emitted"
        );
    }

    #[test]
    fn right_on_collection_var_dispatches_start_collection() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let collection_var = VariableInfo {
            index: 0,
            value: VariableValue::ObjectRef {
                id: 0xAB,
                class_name: "ArrayList".to_string(),
                entry_count: Some(5),
            },
        };
        state.toggle_expand(10, vec![collection_var]);
        state.set_cursor(rc_var(10, 0));
        assert_eq!(state.selected_var_entry_count(), Some(5));
        assert!(!state.expansion.collection_chunks.contains_key(&0xAB));
    }

    #[test]
    fn cursor_collection_id_on_entry_with_field_path_returns_object_field_restore() {
        let frames = vec![make_frame(1)];
        let mut state = StackState::new(frames);
        state.set_cursor(rc_coll_entry(1, 0, &[2], 0xA, 0));
        let (cid, restore) = state.cursor_collection_id().expect("should return Some");
        assert_eq!(cid, 0xA);
        assert_eq!(restore, rc_field(1, 0, &[2]));
    }

    #[test]
    fn left_from_collection_entry_inside_object_field_navigates_to_field_row() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let obj_var = VariableInfo {
            index: 0,
            value: VariableValue::ObjectRef {
                id: 100,
                class_name: "MyObject".to_string(),
                entry_count: None,
            },
        };
        state.toggle_expand(10, vec![obj_var]);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
            100,
            vec![
                FieldInfo {
                    name: "count".to_string(),
                    value: FieldValue::Int(42),
                },
                FieldInfo {
                    name: "name".to_string(),
                    value: FieldValue::ObjectRef {
                        id: 300,
                        class_name: "String".to_string(),
                        entry_count: None,
                        inline_value: None,
                    },
                },
                FieldInfo {
                    name: "items".to_string(),
                    value: FieldValue::ObjectRef {
                        id: 200,
                        class_name: "ArrayList".to_string(),
                        entry_count: Some(1),
                        inline_value: None,
                    },
                },
            ],
        );
        state
            .expansion
            .expansion_phases
            .insert(path_field(10, 0, &[2]), ExpansionPhase::Expanded);
        state.expansion.collection_chunks.insert(
            200,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 500,
                            class_name: "Item".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        state.set_cursor(rc_coll_entry(10, 0, &[2], 200, 0));
        let flat = state.flat_items();
        let array_field_cursor = rc_field(10, 0, &[2]);
        assert!(
            flat.contains(&array_field_cursor),
            "flat_items must contain field[2]; got: {flat:?}"
        );
        assert_eq!(
            state.parent_cursor(),
            Some(array_field_cursor.clone()),
            "parent_cursor() from CollEntry(fp:[2]) must be field[2]"
        );
        state.set_cursor(array_field_cursor.clone());
        assert_eq!(state.cursor(), &array_field_cursor);
    }

    #[test]
    fn parent_cursor_on_collection_entry_uses_path_parent_for_nested_collection() {
        // In the new model, parent_cursor() simply calls path.parent(). When cursor is
        // CollEntry(frame=1, var=0, coll=0xBB, entry=0) with no field prefix,
        // the parent is Var(frame=1, var=0).
        let frames = vec![make_frame(1)];
        let mut state = StackState::new(frames);
        state.set_cursor(rc_coll_entry(1, 0, &[], 0xBB, 0));
        assert_eq!(state.parent_cursor(), Some(rc_var(1, 0)));
    }

    #[test]
    fn left_on_collection_entry_obj_field_with_open_collection_detects_collapse() {
        // setup rebuilt to a walker-visible tree (Option A, L4 Task 5.2) — the old
        // detached-cursor state is unreachable in production.
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_collection_var(0, 0xAA, 1)]);
        state.expansion.expansion_phases.insert(
            NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build(),
            ExpansionPhase::Expanded,
        );
        state.expansion.collection_chunks.insert(
            0xAA,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 200,
                            class_name: "CustomType".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        state.set_expansion_done_at_path(
            &path_coll_entry(10, 0, &[], 0xAA, 0),
            200,
            vec![
                FieldInfo {
                    name: "x".to_string(),
                    value: FieldValue::Int(1),
                },
                FieldInfo {
                    name: "y".to_string(),
                    value: FieldValue::Int(2),
                },
                FieldInfo {
                    name: "items".to_string(),
                    value: FieldValue::ObjectRef {
                        id: 300,
                        class_name: "int[]".to_string(),
                        entry_count: Some(5),
                        inline_value: None,
                    },
                },
            ],
        );
        state.expansion.collection_chunks.insert(
            300,
            CollectionChunks {
                total_count: 5,
                eager_page: None,
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        state.set_cursor(rc_coll_entry_field(10, 0, &[], 0xAA, 0, &[2]));
        let coll_info = state.selected_collection_entry_obj_field_collection_info();
        assert_eq!(
            coll_info,
            Some((300, 5)),
            "must detect inner array collection info"
        );
        assert!(state.expansion.collection_chunks.contains_key(&300));
    }
}

/// Viewport scroll offset management and cursor-centering logic.
mod scroll_tests {
    use super::*;

    // --- Scroll view tests ---

    #[test]
    fn scroll_view_down_shifts_offset_without_moving_cursor() {
        let frames = (0..5).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.move_down(); // frame 1
        state.move_down(); // frame 2
        state.set_visible_height(3);
        state.set_list_state_offset_for_test(0);
        state.scroll_view_down();
        assert_eq!(state.list_state_offset_for_test(), 1);
        assert_eq!(state.selected_frame_id(), Some(2));
    }

    #[test]
    fn scroll_view_up_shifts_offset_without_moving_cursor() {
        let frames = (0..5).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.move_down(); // frame 1
        state.set_visible_height(3);
        state.set_list_state_offset_for_test(1);
        state.scroll_view_up();
        assert_eq!(state.list_state_offset_for_test(), 0);
        assert_eq!(state.selected_frame_id(), Some(1));
    }

    #[test]
    fn scroll_view_down_snaps_back_when_cursor_would_leave_viewport() {
        let frames = (0..5).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.set_visible_height(3);
        state.scroll_view_down();
        assert_eq!(state.list_state_offset_for_test(), 0);
        assert_eq!(state.selected_frame_id(), Some(0));
    }

    #[test]
    fn scroll_view_up_snaps_when_cursor_at_bottom_of_viewport() {
        let frames = (0..5).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.move_down();
        state.move_down();
        state.move_down();
        state.move_down();
        state.set_visible_height(2);
        state.set_list_state_offset_for_test(3);
        state.scroll_view_up();
        assert_eq!(state.list_state_offset_for_test(), 3);
        assert_eq!(state.selected_frame_id(), Some(4));
    }

    #[test]
    fn scroll_view_no_op_when_no_frames() {
        let mut state = StackState::new(vec![]);
        state.set_visible_height(5);
        state.scroll_view_up();
        state.scroll_view_down();
        assert_eq!(state.list_state_offset_for_test(), 0);
    }

    #[test]
    fn scroll_view_no_op_when_visible_height_zero() {
        let frames = (0..5).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.move_down();
        state.move_down();
        state.set_visible_height(0);
        state.set_list_state_offset_for_test(0);
        state.scroll_view_up();
        state.scroll_view_down();
        assert_eq!(state.list_state_offset_for_test(), 0);
        assert_eq!(state.selected_frame_id(), Some(2));
    }

    #[test]
    fn scroll_view_down_no_op_when_list_fits_in_viewport() {
        let frames = (0..3).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.move_down();
        state.set_visible_height(10);
        state.scroll_view_down();
        assert_eq!(state.list_state_offset_for_test(), 0);
        assert_eq!(state.selected_frame_id(), Some(1));
    }

    #[test]
    fn scroll_view_down_clamps_stale_offset_before_increment() {
        let frames = (0..5).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.move_down();
        state.move_down();
        state.set_visible_height(3);
        state.set_list_state_offset_for_test(usize::MAX);
        state.scroll_view_down();
        assert_eq!(state.list_state_offset_for_test(), 2);
        assert_eq!(state.selected_frame_id(), Some(2));
    }

    #[test]
    fn center_view_on_selection_places_cursor_near_middle() {
        let frames = (0..12).map(make_frame).collect();
        let mut state = StackState::new(frames);
        for _ in 0..7 {
            state.move_down();
        }
        state.set_visible_height(5);
        state.set_list_state_offset_for_test(0);
        state.center_view_on_selection();
        assert_eq!(state.list_state_offset_for_test(), 5);
        assert_eq!(state.selected_frame_id(), Some(7));
    }

    #[test]
    fn center_view_on_selection_clamps_at_top() {
        let frames = (0..10).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.move_down();
        state.set_visible_height(5);
        state.set_list_state_offset_for_test(4);
        state.center_view_on_selection();
        assert_eq!(state.list_state_offset_for_test(), 0);
        assert_eq!(state.selected_frame_id(), Some(1));
    }

    #[test]
    fn center_view_on_selection_clamps_at_bottom() {
        let frames = (0..10).map(make_frame).collect();
        let mut state = StackState::new(frames);
        for _ in 0..9 {
            state.move_down();
        }
        state.set_visible_height(5);
        state.set_list_state_offset_for_test(0);
        state.center_view_on_selection();
        assert_eq!(state.list_state_offset_for_test(), 5);
        assert_eq!(state.selected_frame_id(), Some(9));
    }

    #[test]
    fn center_view_on_selection_no_op_when_visible_height_zero() {
        let frames = (0..5).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.move_down();
        state.move_down();
        state.set_visible_height(0);
        state.set_list_state_offset_for_test(1);
        state.center_view_on_selection();
        assert_eq!(state.list_state_offset_for_test(), 1);
        assert_eq!(state.selected_frame_id(), Some(2));
    }

    #[test]
    fn scroll_view_page_down_shifts_offset_without_moving_cursor() {
        let frames = (0..12).map(make_frame).collect();
        let mut state = StackState::new(frames);
        for _ in 0..7 {
            state.move_down();
        }
        state.set_visible_height(4);
        state.set_list_state_offset_for_test(0);
        state.scroll_view_page_down();
        assert_eq!(state.list_state_offset_for_test(), 4);
        assert_eq!(state.selected_frame_id(), Some(7));
    }

    #[test]
    fn scroll_view_page_up_shifts_offset_without_moving_cursor() {
        let frames = (0..12).map(make_frame).collect();
        let mut state = StackState::new(frames);
        for _ in 0..7 {
            state.move_down();
        }
        state.set_visible_height(4);
        state.set_list_state_offset_for_test(8);
        state.scroll_view_page_up();
        assert_eq!(state.list_state_offset_for_test(), 4);
        assert_eq!(state.selected_frame_id(), Some(7));
    }

    #[test]
    fn scroll_view_page_down_snaps_back_when_cursor_would_leave_viewport() {
        let frames = (0..12).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.set_visible_height(4);
        state.set_list_state_offset_for_test(0);
        state.scroll_view_page_down();
        assert_eq!(state.list_state_offset_for_test(), 0);
        assert_eq!(state.selected_frame_id(), Some(0));
    }

    #[test]
    fn scroll_view_page_up_snaps_when_cursor_at_bottom_edge() {
        let frames = (0..12).map(make_frame).collect();
        let mut state = StackState::new(frames);
        for _ in 0..11 {
            state.move_down();
        }
        state.set_visible_height(4);
        state.set_list_state_offset_for_test(8);
        state.scroll_view_page_up();
        assert_eq!(state.list_state_offset_for_test(), 8);
        assert_eq!(state.selected_frame_id(), Some(11));
    }
}

/// Static field section rendering: separators, overflow rows, and navigability.
mod static_fields_rendering_tests {
    use super::*;

    // --- Static field rendering tests ---

    #[test]
    fn render_static_section_for_collection_entry_object() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
            0xA00,
            vec![FieldInfo {
                name: "items".to_string(),
                value: FieldValue::ObjectRef {
                    id: 0xC00,
                    class_name: "java.util.ArrayList".to_string(),
                    entry_count: Some(1),
                    inline_value: None,
                },
            }],
        );
        state
            .expansion
            .expansion_phases
            .insert(path_field(10, 0, &[0]), ExpansionPhase::Expanded);
        state.expansion.collection_chunks.insert(
            0xC00,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 0x700,
                            class_name: "Node".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        state.set_expansion_done_at_path(
            &path_coll_entry(10, 0, &[0], 0xC00, 0),
            0x700,
            vec![FieldInfo {
                name: "value".to_string(),
                value: FieldValue::Int(7),
            }],
        );
        state.set_static_fields(
            0x700,
            vec![FieldInfo {
                name: "STATIC_ONE".to_string(),
                value: FieldValue::Int(1),
            }],
        );
        // Toggle static section open for the entry path
        let entry_path = path_coll_entry(10, 0, &[0], 0xC00, 0);
        state.expansion.toggle_static_section(&entry_path);
        let rendered: Vec<String> = state.build_items().into_iter().map(item_text).collect();
        assert!(
            rendered.iter().any(|l| l.contains("[static fields]")),
            "static header must be rendered: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|l| l.contains("STATIC_ONE: 1")),
            "static field row must be rendered: {rendered:?}"
        );
        assert_eq!(state.flat_items().len(), state.build_items().len());
    }

    #[test]
    fn render_collection_entry_static_helper_rows_not_navigable() {
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var_object_ref(0, 0xB00)]);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
            0xB00,
            vec![FieldInfo {
                name: "items".to_string(),
                value: FieldValue::ObjectRef {
                    id: 0xC10,
                    class_name: "java.util.ArrayList".to_string(),
                    entry_count: Some(1),
                    inline_value: None,
                },
            }],
        );
        state
            .expansion
            .expansion_phases
            .insert(path_field(10, 0, &[0]), ExpansionPhase::Expanded);
        state.expansion.collection_chunks.insert(
            0xC10,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 0x710,
                            class_name: "Node".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        state.set_expansion_done_at_path(
            &path_coll_entry(10, 0, &[0], 0xC10, 0),
            0x710,
            vec![FieldInfo {
                name: "v".to_string(),
                value: FieldValue::Int(9),
            }],
        );
        let static_fields: Vec<FieldInfo> = (0..21)
            .map(|idx| FieldInfo {
                name: format!("S_{idx}"),
                value: FieldValue::Int(idx),
            })
            .collect();
        state.set_static_fields(0x710, static_fields);
        // Toggle static section open for the collection entry
        let entry_path = path_coll_entry(10, 0, &[0], 0xC10, 0);
        state.expansion.toggle_static_section(&entry_path);

        state.move_down(); // Frame(10) -> Var
        state.move_down(); // Var -> items field[0]
        state.move_down(); // items field -> entry[0]
        state.move_down(); // entry[0] -> entry obj field[0]
        // Should be on coll_entry_field: field[0] within entry[0] of coll 0xC10
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if p.segments().iter().any(|s| matches!(s, PathSegment::CollectionEntry(CollectionId(0xC10), EntryIdx(0))))
                && matches!(p.segments().last(), Some(PathSegment::Field(FieldIdx(0))))),
            "cursor must be on entry obj field[0], got: {:?}",
            state.cursor()
        );

        // Navigate through [static fields] header
        state.move_down(); // → SectionHeader
        state.move_down(); // → static field 0
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if p.segments().last().is_some_and(|s| matches!(s, PathSegment::StaticField(StaticFieldIdx(0))))),
            "cursor must be on static field 0, got: {:?}",
            state.cursor()
        );

        // Reach last rendered static field (idx 19)
        for _ in 0..19 {
            state.move_down();
        }
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if p.segments().last().is_some_and(|s| matches!(s, PathSegment::StaticField(StaticFieldIdx(19))))),
            "cursor must be on static field 19, got: {:?}",
            state.cursor()
        );

        // Skip non-interactive overflow row
        state.move_down();
        assert_eq!(state.cursor(), &rc_frame(20));

        // Moving up must also skip overflow and land back on static idx 19
        state.move_up();
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if p.segments().last().is_some_and(|s| matches!(s, PathSegment::StaticField(StaticFieldIdx(19))))),
            "cursor must be on static field 19 after move_up, got: {:?}",
            state.cursor()
        );
    }

    #[test]
    fn render_static_section_separator_not_navigable() {
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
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
                name: "STATIC_ONE".to_string(),
                value: FieldValue::Int(42),
            }],
        );
        state
            .expansion
            .toggle_static_section(&path_field(10, 0, &[]));

        state.move_down(); // Frame(10) -> Var
        state.move_down(); // Var -> instance field[0]
        assert_eq!(state.cursor(), &rc_field(10, 0, &[0]));

        // Navigate through [static fields] header
        state.move_down(); // → SectionHeader
        state.move_down(); // → StaticField[0]
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if matches!(p.segments().last(), Some(PathSegment::StaticField(StaticFieldIdx(0))))),
            "cursor must be on static field 0, got: {:?}",
            state.cursor()
        );

        // Move up lands on SectionHeader (now navigable)
        state.move_up();
        assert!(
            matches!(state.cursor(), RenderCursor::SectionHeader(_)),
            "cursor must be on SectionHeader, got: {:?}",
            state.cursor()
        );
        // One more move_up → field[0]
        state.move_up();
        assert_eq!(state.cursor(), &rc_field(10, 0, &[0]));
    }

    #[test]
    fn render_static_overflow_row_not_navigable() {
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var_object_ref(0, 0xB00)]);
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

        state.move_down(); // Frame(10) -> Var
        state.move_down(); // Var -> instance field
        state.move_down(); // instance field -> SectionHeader
        state.move_down(); // SectionHeader -> static[0]
        for _ in 0..19 {
            state.move_down();
        }
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if matches!(p.segments().last(), Some(PathSegment::StaticField(StaticFieldIdx(19))))),
            "cursor must be on static field 19, got: {:?}",
            state.cursor()
        );

        // Must skip non-interactive overflow row to next interactive row
        state.move_down();
        assert_eq!(state.cursor(), &rc_frame(20));

        // And skip overflow row when navigating upward
        state.move_up();
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if matches!(p.segments().last(), Some(PathSegment::StaticField(StaticFieldIdx(19))))),
            "cursor must be on static field 19 after move_up, got: {:?}",
            state.cursor()
        );
    }

    #[test]
    fn static_object_field_rows_are_emitted_and_navigable() {
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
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
        // Expand 0xB00 at the *static* field path, not a
        // regular field path — `emit_static_object_children`
        // looks up `expansion_state_for_path` using
        // `StaticField(0)`, not `Field(0)`.
        let static_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
            .static_field(StaticFieldIdx(0))
            .build();
        state.set_expansion_done_at_path(
            &static_path,
            0xB00,
            vec![FieldInfo {
                name: "leaf".to_string(),
                value: FieldValue::Int(7),
            }],
        );
        state
            .expansion
            .toggle_static_section(&path_field(10, 0, &[]));

        state.move_down(); // Frame(10) -> Var
        state.move_down(); // Var -> instance field
        state.move_down(); // instance field -> SectionHeader
        state.move_down(); // SectionHeader -> static field[0]
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if matches!(p.segments().last(), Some(PathSegment::StaticField(StaticFieldIdx(0))))),
            "cursor must be on static field 0, got: {:?}",
            state.cursor()
        );

        state.move_down(); // static field -> static object child field
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if matches!(p.segments().last(), Some(PathSegment::Field(FieldIdx(0))))
                && p.segments().iter().any(|s| matches!(s, PathSegment::StaticField(_)))),
            "cursor must be on static obj field[0], got: {:?}",
            state.cursor()
        );

        // parent_cursor of static obj field[0] = static field[0]
        assert_eq!(state.parent_cursor(), Some(rc_static_field(10, 0, &[], 0)));

        let rendered: Vec<String> = state.build_items().into_iter().map(item_text).collect();
        assert!(
            rendered.iter().any(|l| l.contains("leaf: 7")),
            "expanded static object children must be rendered: {rendered:?}"
        );
        assert_eq!(state.flat_items().len(), state.build_items().len());
    }

    #[test]
    fn collection_entry_static_object_field_rows_are_emitted() {
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var_object_ref(0, 0xC00)]);
        state.set_expansion_done_at_path(
            &path_field(10, 0, &[]),
            0xC00,
            vec![FieldInfo {
                name: "items".to_string(),
                value: FieldValue::ObjectRef {
                    id: 0xD00,
                    class_name: "java.util.ArrayList".to_string(),
                    entry_count: Some(1),
                    inline_value: None,
                },
            }],
        );
        state
            .expansion
            .expansion_phases
            .insert(path_field(10, 0, &[0]), ExpansionPhase::Expanded);
        state.expansion.collection_chunks.insert(
            0xD00,
            CollectionChunks {
                total_count: 1,
                eager_page: Some(CollectionPage {
                    entries: vec![hprof_engine::EntryInfo {
                        index: 0,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 0x710,
                            class_name: "Node".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    }],
                    total_count: 1,
                    offset: 0,
                    has_more: false,
                }),
                chunk_pages: std::collections::HashMap::new(),
            },
        );
        let entry_path = path_coll_entry(10, 0, &[0], 0xD00, 0);
        state.set_expansion_done_at_path(
            &entry_path,
            0x710,
            vec![FieldInfo {
                name: "v".to_string(),
                value: FieldValue::Int(9),
            }],
        );
        state.set_static_fields(
            0x710,
            vec![FieldInfo {
                name: "S_CHILD".to_string(),
                value: FieldValue::ObjectRef {
                    id: 0x720,
                    class_name: "Child".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        // 0x720 is accessed via static field[0] of 0x710
        let static_path = NavigationPathBuilder::extend(entry_path)
            .static_field(StaticFieldIdx(0))
            .build();
        state.set_expansion_done_at_path(
            &static_path,
            0x720,
            vec![FieldInfo {
                name: "x".to_string(),
                value: FieldValue::Int(3),
            }],
        );
        // Toggle static section open for collection entry
        let entry_toggle_path = path_coll_entry(10, 0, &[0], 0xD00, 0);
        state.expansion.toggle_static_section(&entry_toggle_path);

        state.move_down(); // Frame(10) -> Var
        state.move_down(); // Var -> items field[0]
        state.move_down(); // items field -> entry[0]
        state.move_down(); // entry[0] -> entry obj field[0]
        state.move_down(); // -> SectionHeader
        state.move_down(); // -> StaticField[0]
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if p.segments().last().is_some_and(|s| matches!(s, PathSegment::StaticField(StaticFieldIdx(0))))),
            "cursor must be on static field 0, got: {:?}",
            state.cursor()
        );

        state.move_down(); // -> static child field
        assert!(
            matches!(state.cursor(), RenderCursor::At(p)
                if matches!(p.segments().last(), Some(PathSegment::Field(FieldIdx(0))))
                && p.segments().iter().any(|s| matches!(s, PathSegment::StaticField(_)))),
            "cursor must be on static obj child field[0], got: {:?}",
            state.cursor()
        );

        let rendered: Vec<String> = state.build_items().into_iter().map(item_text).collect();
        assert!(
            rendered.iter().any(|l| l.contains("x: 3")),
            "expanded collection-entry static object children must be rendered: {rendered:?}"
        );
        assert_eq!(state.flat_items().len(), state.build_items().len());
    }
}

/// NavigationPath construction, parent resolution, and left/right traversal.
mod navigation_path_tests {
    use super::*;

    // --- Story 9.3: parent_cursor() and Left/Right edge cases ---

    #[test]
    fn parent_cursor_on_frame_returns_none() {
        let frames = vec![make_frame(1)];
        let mut state = StackState::new(frames);
        state.set_cursor(rc_frame(1));
        assert_eq!(state.parent_cursor(), None);
    }

    #[test]
    fn parent_cursor_on_var_returns_on_frame() {
        let frames = vec![make_frame(10), make_frame(20)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var_object_ref(0, 1)]);
        // set cursor on var[0] of frame 20 (frame_idx=1 in old notation)
        state.set_cursor(rc_var(20, 0));
        assert_eq!(state.parent_cursor(), Some(rc_frame(20)));
    }

    #[test]
    fn parent_cursor_on_object_field_depth1_returns_on_var() {
        let frames = vec![make_frame(1)];
        let mut state = StackState::new(frames);
        state.set_cursor(rc_field(1, 2, &[3]));
        assert_eq!(state.parent_cursor(), Some(rc_var(1, 2)));
    }

    #[test]
    fn parent_cursor_on_object_field_depth2_returns_shallower_field() {
        let frames = vec![make_frame(1)];
        let mut state = StackState::new(frames);
        state.set_cursor(rc_field(1, 0, &[1, 4]));
        assert_eq!(state.parent_cursor(), Some(rc_field(1, 0, &[1])));
    }

    #[test]
    fn parent_cursor_on_collection_entry_with_field_path_returns_object_field() {
        let frames = vec![make_frame(1)];
        let mut state = StackState::new(frames);
        state.set_cursor(rc_coll_entry(1, 0, &[2], 0xA, 0));
        assert_eq!(state.parent_cursor(), Some(rc_field(1, 0, &[2])));
    }

    #[test]
    fn parent_cursor_on_collection_entry_with_empty_field_path_returns_on_var() {
        let frames = vec![make_frame(1)];
        let mut state = StackState::new(frames);
        state.set_cursor(rc_coll_entry(1, 0, &[], 0xA, 0));
        assert_eq!(state.parent_cursor(), Some(rc_var(1, 0)));
    }

    #[test]
    fn parent_cursor_on_collection_entry_obj_field_returns_collection_entry() {
        let frames = vec![make_frame(1)];
        let mut state = StackState::new(frames);
        state.set_cursor(rc_coll_entry_field(1, 0, &[], 0xA, 3, &[1]));
        assert_eq!(
            state.parent_cursor(),
            Some(rc_coll_entry(1, 0, &[], 0xA, 3))
        );
    }

    #[test]
    fn parent_cursor_on_collection_entry_obj_field_depth2_returns_shallow_obj_field() {
        let frames = vec![make_frame(1)];
        let mut state = StackState::new(frames);
        state.set_cursor(rc_coll_entry_field(1, 0, &[], 0xA, 3, &[1, 3]));
        assert_eq!(
            state.parent_cursor(),
            Some(rc_coll_entry_field(1, 0, &[], 0xA, 3, &[1]))
        );
    }

    #[test]
    fn left_on_non_expanded_var_navigates_to_frame() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var_object_ref(0, 99)]);
        state.set_cursor(rc_var(10, 0));
        assert_eq!(state.parent_cursor(), Some(rc_frame(10)));
    }

    #[test]
    fn left_on_non_expanded_frame_is_noop() {
        let frames = vec![make_frame(10)];
        let state = StackState::new(frames);
        assert!(!state.is_expanded(10));
        assert_eq!(state.parent_cursor(), None);
        assert_eq!(state.cursor(), &rc_frame(10));
    }

    #[test]
    fn left_on_expanded_var_collapses_not_navigates() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var_object_ref(0, 99)]);
        let var_path = path_field(10, 0, &[]);
        state.set_expansion_done_at_path(&var_path, 99, vec![]);
        state.set_cursor(rc_var(10, 0));
        assert_eq!(
            state.expansion_state_for_path(&var_path),
            ExpansionPhase::Expanded,
        );
        assert_eq!(state.parent_cursor(), Some(rc_frame(10)));
        assert_eq!(
            state.expansion_state_for_path(&var_path),
            ExpansionPhase::Expanded,
        );
    }

    #[test]
    fn left_on_primitive_var_navigates_to_frame() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        state.toggle_expand(10, vec![make_var(0, 0)]);
        state.set_cursor(rc_var(10, 0));
        assert!(
            state.selected_object_id().is_none(),
            "Null var must have no object_id"
        );
        assert_eq!(state.parent_cursor(), Some(rc_frame(10)));
    }

    #[test]
    fn nav_path_two_builders_same_logical_path_are_eq_and_same_hash() {
        let fid = FrameId(10);
        let vid = VarIdx(2);
        let fi = FieldIdx(3);
        let path_a = NavigationPathBuilder::new(fid, vid).field(fi).build();
        let path_b = NavigationPathBuilder::new(fid, vid).field(fi).build();
        assert_eq!(path_a, path_b);
        assert_eq!(nav_hash(&path_a), nav_hash(&path_b));
    }

    #[test]
    #[should_panic]
    fn nav_path_build_panics_when_frame_at_position_2() {
        let bad = NavigationPath::from_raw(vec![
            PathSegment::Frame(FrameId(1)),
            PathSegment::Var(VarIdx(0)),
            PathSegment::Frame(FrameId(2)),
        ]);
        let _b = NavigationPathBuilder::extend(bad).build();
    }

    #[test]
    #[should_panic]
    fn nav_path_build_panics_when_var_at_position_2() {
        let bad = NavigationPath::from_raw(vec![
            PathSegment::Frame(FrameId(1)),
            PathSegment::Var(VarIdx(0)),
            PathSegment::Var(VarIdx(1)),
        ]);
        let _b = NavigationPathBuilder::extend(bad).build();
    }

    #[test]
    fn nav_path_parent_returns_none_on_frame_only() {
        let path = NavigationPathBuilder::frame_only(FrameId(42));
        assert_eq!(path.parent(), None);
    }

    #[test]
    fn nav_path_parent_returns_frame_only_on_depth_2() {
        let path = NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build();
        let parent = path.parent().expect("depth-2 must have parent");
        assert_eq!(parent, NavigationPathBuilder::frame_only(FrameId(1)));
    }

    #[test]
    fn nav_path_parent_truncates_at_depth_3_plus() {
        let path = NavigationPathBuilder::new(FrameId(1), VarIdx(0))
            .field(FieldIdx(2))
            .build();
        let parent = path.parent().expect("depth-3 must have parent");
        let expected = NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build();
        assert_eq!(parent, expected);
    }

    #[test]
    fn nav_path_frame_only_builds_valid_depth1_path() {
        let path = NavigationPathBuilder::frame_only(FrameId(7));
        assert_eq!(path.segments().len(), 1);
        assert!(matches!(path.segments()[0], PathSegment::Frame(FrameId(7))));
    }

    // --- Task 18: instance-scoped expansion ---

    #[test]
    fn expansion_at_path_a_does_not_affect_path_b() {
        use hprof_engine::{FieldInfo, FieldValue};
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![
            make_var_object_ref(0, 100),
            make_var_object_ref(1, 100), // same object_id
        ];
        state.toggle_expand(10, vars);

        let path_a = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        let path_b = NavigationPathBuilder::new(FrameId(10), VarIdx(1)).build();

        let fields = vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(1),
        }];
        state.set_expansion_done_at_path(&path_a, 100, fields);

        assert_eq!(
            state.expansion_state_for_path(&path_b),
            ExpansionPhase::Collapsed,
            "expansion at path A must not affect path B"
        );
    }
}

/// Path-based expand state isolation tests (Story 12.1, Task 6).
mod path_isolation_tests {
    use super::*;
    use hprof_engine::{FieldInfo, FieldValue};

    fn path_var(frame_id: u64, var_idx: usize) -> NavigationPath {
        NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx)).build()
    }

    fn path_field(frame_id: u64, var_idx: usize, field_indices: &[usize]) -> NavigationPath {
        let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
        for &fi in field_indices {
            b = b.field(FieldIdx(fi));
        }
        b.build()
    }

    fn path_static_field(
        frame_id: u64,
        var_idx: usize,
        field_indices: &[usize],
        static_idx: usize,
    ) -> NavigationPath {
        let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
        for &fi in field_indices {
            b = b.field(FieldIdx(fi));
        }
        b.static_field(StaticFieldIdx(static_idx)).build()
    }

    fn simple_fields() -> Vec<FieldInfo> {
        vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(42),
        }]
    }

    // 6.1: Phase isolation — expand at path A, path B
    // stays collapsed.
    #[test]
    fn phase_isolation_expand_a_b_stays_collapsed() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 0x100)];
        state.toggle_expand(10, vars);

        // Path A: Frame(10)/Var(0)/Field(0)
        let path_a = path_field(10, 0, &[0]);
        // Path B: Frame(10)/Var(0)/Field(1)
        let path_b = path_field(10, 0, &[1]);

        state.set_expansion_done_at_path(&path_a, 0x100, simple_fields());

        assert_eq!(
            state.expansion_state_for_path(&path_a),
            ExpansionPhase::Expanded,
            "path A must be Expanded"
        );
        assert_eq!(
            state.expansion_state_for_path(&path_b),
            ExpansionPhase::Collapsed,
            "path B must remain Collapsed"
        );
    }

    // 6.2: Data sharing — same object at paths A and B
    // share object_fields cache.
    #[test]
    fn data_sharing_same_object_shares_cache() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 0x100), make_var_object_ref(1, 0x100)];
        state.toggle_expand(10, vars);

        let path_a = path_var(10, 0);
        let fields = vec![
            FieldInfo {
                name: "a".to_string(),
                value: FieldValue::Int(1),
            },
            FieldInfo {
                name: "b".to_string(),
                value: FieldValue::Int(2),
            },
        ];
        state.set_expansion_done_at_path(&path_a, 0x100, fields);

        // Data cache is keyed by object_id, not path.
        let cached = state.expansion.object_fields.get(&0x100);
        assert!(cached.is_some(), "object_fields must contain 0x100");
        assert_eq!(cached.unwrap().len(), 2);

        // Expanding path B for the same object reuses
        // the same cache slot.
        let path_b = path_var(10, 1);
        state.set_expansion_done_at_path(
            &path_b,
            0x100,
            vec![FieldInfo {
                name: "replaced".to_string(),
                value: FieldValue::Int(99),
            }],
        );

        // Cache is shared — last write wins.
        let cached = state.expansion.object_fields.get(&0x100);
        assert_eq!(
            cached.unwrap().len(),
            1,
            "cache must be overwritten (shared by object_id)"
        );
    }

    // 6.3: Enum self-reference — collapse static field,
    // parent remains expanded.
    #[test]
    fn collapse_static_field_parent_stays_expanded() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 0x200)];
        state.toggle_expand(10, vars);

        // Expand object 0x200 at the var-level path.
        let parent_path = path_var(10, 0);
        let fields = vec![FieldInfo {
            name: "value".to_string(),
            value: FieldValue::Int(1),
        }];
        state.set_expansion_done_at_path(&parent_path, 0x200, fields);

        // Expand the static field referencing the same
        // object (self-ref) at StaticField(0).
        let static_path = path_static_field(10, 0, &[], 0);
        state.set_expansion_done_at_path(&static_path, 0x200, simple_fields());

        assert_eq!(
            state.expansion_state_for_path(&static_path),
            ExpansionPhase::Expanded,
            "static field path must be Expanded"
        );
        assert_eq!(
            state.expansion_state_for_path(&parent_path),
            ExpansionPhase::Expanded,
            "parent path must be Expanded"
        );

        // Collapse the static field path only.
        state.collapse_object(&static_path);

        assert_eq!(
            state.expansion_state_for_path(&static_path),
            ExpansionPhase::Collapsed,
            "static field path must be Collapsed"
        );
        assert_eq!(
            state.expansion_state_for_path(&parent_path),
            ExpansionPhase::Expanded,
            "parent path must remain Expanded"
        );
    }

    // 6.4: Collapse at path removes only that path's
    // phase.
    #[test]
    fn collapse_at_path_removes_only_that_path() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 0x100), make_var_object_ref(1, 0x200)];
        state.toggle_expand(10, vars);

        let path_a = path_var(10, 0);
        let path_b = path_var(10, 1);

        state.set_expansion_done_at_path(&path_a, 0x100, simple_fields());
        state.set_expansion_done_at_path(&path_b, 0x200, simple_fields());

        assert_eq!(
            state.expansion_state_for_path(&path_a),
            ExpansionPhase::Expanded,
        );
        assert_eq!(
            state.expansion_state_for_path(&path_b),
            ExpansionPhase::Expanded,
        );

        // Collapse only path A.
        state.collapse_object(&path_a);

        assert_eq!(
            state.expansion_state_for_path(&path_a),
            ExpansionPhase::Collapsed,
            "path A must be Collapsed after collapse"
        );
        assert_eq!(
            state.expansion_state_for_path(&path_b),
            ExpansionPhase::Expanded,
            "path B must remain Expanded"
        );
    }

    // 6.5: Collapse last path for object_id — phase is
    // Collapsed; data cache cleanup is deferred.
    #[test]
    fn collapse_last_path_phase_collapsed_data_deferred() {
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 0x100)];
        state.toggle_expand(10, vars);

        let path_a = path_var(10, 0);
        state.set_expansion_done_at_path(&path_a, 0x100, simple_fields());

        // Collapse the only expanded path for 0x100.
        state.collapse_object(&path_a);

        assert_eq!(
            state.expansion_state_for_path(&path_a),
            ExpansionPhase::Collapsed,
            "phase must be Collapsed"
        );

        // Data cache cleanup is deferred to LRU — the
        // object_fields entry may still be present.
        // We only assert that the phase is Collapsed.
        // (Current impl does NOT eagerly remove data.)
        let data_still_cached = state.expansion.object_fields.contains_key(&0x100);
        assert!(
            data_still_cached,
            "data cache is deferred (LRU), so entry stays"
        );
    }

    // 6.6: poll_expansions with stale path — must not
    // panic. We simulate by calling
    // set_expansion_done_at_path on a path that no
    // longer exists in the current frame tree.
    #[test]
    fn stale_path_expansion_does_not_panic() {
        // Start with frame 10, expand a var.
        let frames = vec![make_frame(10)];
        let mut state = StackState::new(frames);
        let vars = vec![make_var_object_ref(0, 0x300)];
        state.toggle_expand(10, vars);

        let stale_path = path_var(10, 0);

        // Simulate thread switch: replace frames entirely.
        let new_frames = vec![make_frame(20)];
        state = StackState::new(new_frames);

        // The stale_path references frame 10 which no
        // longer exists. Applying an expansion result
        // to it must not panic.
        state.set_expansion_done_at_path(&stale_path, 0x300, simple_fields());

        // The phase is recorded (orphaned but harmless).
        assert_eq!(
            state.expansion_state_for_path(&stale_path),
            ExpansionPhase::Expanded,
            "stale path expansion must not panic"
        );

        // The data cache is populated regardless.
        assert!(state.expansion.object_fields.contains_key(&0x300),);
    }
}

// === Task 1.5/1.6: Static section collapse state tests ===

#[test]
fn toggle_static_section_on_fresh_registry_returns_true() {
    let mut reg = ExpansionRegistry::new();
    let path = NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build();
    let result = reg.toggle_static_section(&path);
    assert!(result, "first toggle should expand (return true)");
    assert!(reg.is_static_section_expanded(&path));
}

#[test]
fn toggle_static_section_twice_returns_false() {
    let mut reg = ExpansionRegistry::new();
    let path = NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build();
    reg.toggle_static_section(&path);
    let result = reg.toggle_static_section(&path);
    assert!(!result, "second toggle should collapse (return false)");
    assert!(!reg.is_static_section_expanded(&path));
}

// === Task 2.3: emit_static_rows collapsed → only SectionHeader ===

#[test]
fn emit_static_rows_collapsed_only_section_header() {
    let frames = vec![make_frame(10)];
    let mut state = StackState::new(frames);
    state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
    state.set_expansion_done_at_path(
        &path_field(10, 0, &[]),
        0xA00,
        vec![FieldInfo {
            name: "inst".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.set_static_fields(
        0xA00,
        vec![
            FieldInfo {
                name: "S1".to_string(),
                value: FieldValue::Int(1),
            },
            FieldInfo {
                name: "S2".to_string(),
                value: FieldValue::Int(2),
            },
        ],
    );
    // Static section is collapsed by default
    let flat = state.flat_items();
    let header_count = flat
        .iter()
        .filter(|c| matches!(c, RenderCursor::SectionHeader(_)))
        .count();
    assert_eq!(header_count, 1, "SectionHeader must be emitted");
    let static_field_count = flat
        .iter()
        .filter(|c| {
            if let RenderCursor::At(p) = c {
                p.segments()
                    .iter()
                    .any(|s| matches!(s, PathSegment::StaticField(_)))
            } else {
                false
            }
        })
        .count();
    assert_eq!(
        static_field_count, 0,
        "no static field cursors when collapsed"
    );
    let overflow_count = flat
        .iter()
        .filter(|c| matches!(c, RenderCursor::OverflowRow(_)))
        .count();
    assert_eq!(overflow_count, 0, "no overflow when collapsed");
}

// === Task 2.4: emit_static_rows after toggle → fields visible ===

#[test]
fn emit_static_rows_after_toggle_shows_fields() {
    let frames = vec![make_frame(10)];
    let mut state = StackState::new(frames);
    state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
    state.set_expansion_done_at_path(
        &path_field(10, 0, &[]),
        0xA00,
        vec![FieldInfo {
            name: "inst".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.set_static_fields(
        0xA00,
        vec![
            FieldInfo {
                name: "S1".to_string(),
                value: FieldValue::Int(1),
            },
            FieldInfo {
                name: "S2".to_string(),
                value: FieldValue::Int(2),
            },
        ],
    );
    let parent_path = path_field(10, 0, &[]);
    state.toggle_static_section(&parent_path);
    let flat = state.flat_items();
    let static_field_count = flat
        .iter()
        .filter(|c| {
            if let RenderCursor::At(p) = c {
                p.segments()
                    .iter()
                    .any(|s| matches!(s, PathSegment::StaticField(_)))
            } else {
                false
            }
        })
        .count();
    assert_eq!(
        static_field_count, 2,
        "static field cursors visible after toggle"
    );
}

// === Task 2.5: collection entry static rows collapse gate ===

#[test]
fn emit_collection_entry_static_rows_collapsed() {
    let frames = vec![make_frame(10)];
    let mut state = StackState::new(frames);
    state.toggle_expand(10, vec![make_var_object_ref(0, 0xB00)]);
    state.set_expansion_done_at_path(
        &path_field(10, 0, &[]),
        0xB00,
        vec![FieldInfo {
            name: "items".to_string(),
            value: FieldValue::ObjectRef {
                id: 0xC00,
                class_name: "java.util.ArrayList".to_string(),
                entry_count: Some(1),
                inline_value: None,
            },
        }],
    );
    state
        .expansion
        .expansion_phases
        .insert(path_field(10, 0, &[0]), ExpansionPhase::Expanded);
    state.expansion.collection_chunks.insert(
        0xC00,
        CollectionChunks {
            total_count: 1,
            eager_page: Some(CollectionPage {
                entries: vec![hprof_engine::EntryInfo {
                    index: 0,
                    key: None,
                    value: FieldValue::ObjectRef {
                        id: 0x700,
                        class_name: "Node".to_string(),
                        entry_count: None,
                        inline_value: None,
                    },
                }],
                total_count: 1,
                offset: 0,
                has_more: false,
            }),
            chunk_pages: std::collections::HashMap::new(),
        },
    );
    state.set_expansion_done_at_path(
        &path_coll_entry(10, 0, &[0], 0xC00, 0),
        0x700,
        vec![FieldInfo {
            name: "value".to_string(),
            value: FieldValue::Int(7),
        }],
    );
    state.set_static_fields(
        0x700,
        vec![FieldInfo {
            name: "STATIC_ONE".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    // Collapsed by default — only SectionHeader, no static fields
    let flat = state.flat_items();
    let static_field_count = flat
        .iter()
        .filter(|c| {
            if let RenderCursor::At(p) = c {
                p.segments()
                    .iter()
                    .any(|s| matches!(s, PathSegment::StaticField(_)))
            } else {
                false
            }
        })
        .count();
    assert_eq!(
        static_field_count, 0,
        "collection entry static fields collapsed by default"
    );
    // Toggle open — now static fields visible
    let entry_path = path_coll_entry(10, 0, &[0], 0xC00, 0);
    state.toggle_static_section(&entry_path);
    let flat = state.flat_items();
    let static_field_count = flat
        .iter()
        .filter(|c| {
            if let RenderCursor::At(p) = c {
                p.segments()
                    .iter()
                    .any(|s| matches!(s, PathSegment::StaticField(_)))
            } else {
                false
            }
        })
        .count();
    assert_eq!(
        static_field_count, 1,
        "collection entry static field visible after toggle"
    );
}

// === Task 4.3: header text with uncapped count ===

#[test]
fn static_header_shows_uncapped_field_count() {
    let frames = vec![make_frame(10)];
    let mut state = StackState::new(frames);
    state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
    state.set_expansion_done_at_path(
        &path_field(10, 0, &[]),
        0xA00,
        vec![FieldInfo {
            name: "inst".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    let statics: Vec<FieldInfo> = (0..25)
        .map(|i| FieldInfo {
            name: format!("S_{i}"),
            value: FieldValue::Int(i),
        })
        .collect();
    state.set_static_fields(0xA00, statics);
    // Collapsed header: ▸ [static fields] (25)
    let rendered: Vec<String> = state.build_items().into_iter().map(item_text).collect();
    assert!(
        rendered.iter().any(|l| l.contains("[static fields] (25)")),
        "header must show real count 25, not capped 20: {rendered:?}"
    );
    assert!(
        rendered.iter().any(|l| l.contains("\u{25B8}")),
        "collapsed indicator must be ▸: {rendered:?}"
    );
    // Toggle open → ▾ [static fields] (25)
    state
        .expansion
        .toggle_static_section(&path_field(10, 0, &[]));
    let rendered: Vec<String> = state.build_items().into_iter().map(item_text).collect();
    assert!(
        rendered.iter().any(|l| l.contains("\u{25BE}")),
        "expanded indicator must be ▾: {rendered:?}"
    );
}

// === Task 3.4: snapshot mode static fields collapsed ===

#[test]
fn render_variable_tree_snapshot_static_collapsed() {
    use crate::views::tree_render::{RenderOptions, TreeRoot, render_variable_tree};
    let mut object_fields = std::collections::HashMap::new();
    object_fields.insert(
        10,
        vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    let mut object_static_fields = std::collections::HashMap::new();
    object_static_fields.insert(
        10,
        vec![FieldInfo {
            name: "CONST".to_string(),
            value: FieldValue::Int(99),
        }],
    );
    let items = render_variable_tree(
        TreeRoot::Subtree { root_id: 10 },
        &object_fields,
        &object_static_fields,
        &std::collections::HashMap::new(),
        &{
            let mut m = std::collections::HashMap::new();
            m.insert(10, ExpansionPhase::Expanded);
            m
        },
        &std::collections::HashMap::new(),
        RenderOptions {
            show_object_ids: false,
            snapshot_mode: true,
            show_hidden: false,
        },
        None,
        None,
        Some(&std::collections::HashSet::new()), // local_collapsed empty => has_data
        None,                                    // static_section_expanded = None
    );
    let texts: Vec<String> = items.into_iter().map(item_text).collect();
    // Static section not shown at all in snapshot mode
    assert!(
        !texts.iter().any(|t| t.contains("[static fields]")),
        "header must not appear in snapshot: {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("CONST")),
        "static field must be hidden in snapshot: {texts:?}"
    );
}

// === Task 6.5: collapse object → static section reset ===

#[test]
fn collapse_object_clears_static_section_state() {
    let frames = vec![make_frame(10)];
    let mut state = StackState::new(frames);
    state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
    let var_path = path_field(10, 0, &[]);
    state.set_expansion_done_at_path(
        &var_path,
        0xA00,
        vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.set_static_fields(
        0xA00,
        vec![FieldInfo {
            name: "S".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    // Toggle static open
    state.expansion.toggle_static_section(&var_path);
    assert!(state.expansion.is_static_section_expanded(&var_path));
    // Collapse the object
    state.collapse_object_recursive(&var_path);
    // Re-expand
    state.set_expansion_done_at_path(
        &var_path,
        0xA00,
        vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.set_static_fields(
        0xA00,
        vec![FieldInfo {
            name: "S".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    // Static section must be collapsed
    assert!(
        !state.expansion.is_static_section_expanded(&var_path),
        "static section must be collapsed after object collapse"
    );
}

// === Task 6.6: thread switch clears static section ===

#[test]
fn thread_switch_resets_static_section() {
    let frames = vec![make_frame(10)];
    let mut state = StackState::new(frames);
    state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
    let var_path = path_field(10, 0, &[]);
    state.expansion.toggle_static_section(&var_path);
    assert!(state.expansion.is_static_section_expanded(&var_path));
    // Simulate thread switch → new state
    let state2 = StackState::new(vec![make_frame(20)]);
    assert!(
        !state2.expansion.is_static_section_expanded(&var_path),
        "fresh state must have collapsed static sections"
    );
}

// === Task 6.7: per-path isolation ===

#[test]
fn static_section_per_path_isolation() {
    let mut reg = ExpansionRegistry::new();
    let path_a = NavigationPathBuilder::new(FrameId(1), VarIdx(0))
        .field(FieldIdx(0))
        .build();
    let path_b = NavigationPathBuilder::new(FrameId(1), VarIdx(0))
        .field(FieldIdx(1))
        .build();
    reg.toggle_static_section(&path_a);
    assert!(reg.is_static_section_expanded(&path_a));
    assert!(
        !reg.is_static_section_expanded(&path_b),
        "path_b must be independent from path_a"
    );
}

#[test]
fn is_static_section_expanded_returns_false_on_unknown_path() {
    let reg = ExpansionRegistry::new();
    let path = NavigationPathBuilder::new(FrameId(42), VarIdx(0)).build();
    assert!(
        !reg.is_static_section_expanded(&path),
        "unknown path should be collapsed"
    );
}

// === M-1 fix: frame collapse clears static section state ===

#[test]
fn frame_collapse_clears_static_section_state() {
    let frames = vec![make_frame(10)];
    let mut state = StackState::new(frames);
    state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
    let var_path = path_field(10, 0, &[]);
    state.set_expansion_done_at_path(
        &var_path,
        0xA00,
        vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.set_static_fields(
        0xA00,
        vec![FieldInfo {
            name: "S".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.expansion.toggle_static_section(&var_path);
    assert!(
        state.expansion.is_static_section_expanded(&var_path),
        "section must be expanded before frame collapse"
    );
    // Collapse the frame — must clear static section state for all its objects
    state.toggle_expand(10, vec![]);
    // Re-expand frame and object
    state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
    state.set_expansion_done_at_path(
        &var_path,
        0xA00,
        vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.set_static_fields(
        0xA00,
        vec![FieldInfo {
            name: "S".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    assert!(
        !state.expansion.is_static_section_expanded(&var_path),
        "static section must be collapsed after frame collapse and re-expand"
    );
}

// === M-1 fix: collapse_all_for_object clears static section state ===

#[test]
fn collapse_all_for_object_clears_static_section_state() {
    let frames = vec![make_frame(10)];
    let mut state = StackState::new(frames);
    state.toggle_expand(10, vec![make_var_object_ref(0, 0xA00)]);
    let var_path = path_field(10, 0, &[]);
    state.set_expansion_done_at_path(
        &var_path,
        0xA00,
        vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.set_static_fields(
        0xA00,
        vec![FieldInfo {
            name: "S".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.expansion.toggle_static_section(&var_path);
    assert!(state.expansion.is_static_section_expanded(&var_path));
    // Simulate LRU eviction
    state.collapse_object_by_id(0xA00);
    // Reload data (simulates re-expansion after eviction)
    state.set_expansion_done_at_path(
        &var_path,
        0xA00,
        vec![FieldInfo {
            name: "x".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    state.set_static_fields(
        0xA00,
        vec![FieldInfo {
            name: "S".to_string(),
            value: FieldValue::Int(1),
        }],
    );
    assert!(
        !state.expansion.is_static_section_expanded(&var_path),
        "static section must be collapsed after LRU eviction and data reload"
    );
}

#[test]
fn expand_target_at_collection_entry_path() {
    use std::collections::HashMap;
    let frames = vec![make_frame(10)];
    // Var 0 is a collection (entry_count = Some(3))
    let vars = vec![VariableInfo {
        index: 0,
        value: VariableValue::ObjectRef {
            id: 42,
            class_name: "ArrayList".to_string(),
            entry_count: Some(3),
        },
    }];
    let mut state = StackState::new(frames);
    state.vars.insert(10, vars);
    state.expanded.insert(10);

    // Set up collection chunks with an eager page
    let page = CollectionPage {
        offset: 0,
        total_count: 3,
        has_more: false,
        entries: vec![
            hprof_engine::EntryInfo {
                index: 0,
                key: None,
                value: FieldValue::ObjectRef {
                    id: 100,
                    class_name: "Item".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            hprof_engine::EntryInfo {
                index: 1,
                key: None,
                value: FieldValue::ObjectRef {
                    id: 101,
                    class_name: "Item".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
        ],
    };
    let chunks = CollectionChunks {
        total_count: 3,
        eager_page: Some(page),
        chunk_pages: HashMap::new(),
    };
    state.expansion.collection_chunks.insert(42, chunks);
    // Mark var path as expanded (collection is open)
    let var_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
    state
        .expansion
        .expansion_phases
        .insert(var_path.clone(), ExpansionPhase::Expanded);

    // Build entry path: Frame(10)/Var(0)/CollectionEntry(42, 0)
    let entry_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
        .collection_entry(CollectionId(42), EntryIdx(0))
        .build();

    // expand_target_at_path should resolve to Object(100)
    let target = state.expand_target_at_path(&entry_path);
    assert!(
        target.is_some(),
        "expand_target_at_path must resolve collection entry; \
         got None"
    );
    match target.unwrap() {
        ExpandTarget::Object(oid) => assert_eq!(oid, 100),
        other => panic!("expected Object(100), got {:?}", other),
    }

    // Also test: entry path should be collapsed
    assert_eq!(
        state.expansion_state_for_path(&entry_path),
        ExpansionPhase::Collapsed,
    );

    // collapsed_expandable_at on the entry should find it
    let targets = state.collapsed_expandable_at(&entry_path);
    assert_eq!(targets.len(), 1, "should find 1 target");
    match &targets[0].0 {
        ExpandTarget::Object(oid) => assert_eq!(*oid, 100),
        other => panic!("expected Object(100), got {:?}", other),
    }
}

#[test]
fn expand_target_at_collection_entry_child_field() {
    use std::collections::HashMap;
    let frames = vec![make_frame(10)];
    let vars = vec![VariableInfo {
        index: 0,
        value: VariableValue::ObjectRef {
            id: 42,
            class_name: "ArrayList".to_string(),
            entry_count: Some(3),
        },
    }];
    let mut state = StackState::new(frames);
    state.vars.insert(10, vars);
    state.expanded.insert(10);

    // Collection page: entry 0 → ObjectRef(100)
    let page = CollectionPage {
        offset: 0,
        total_count: 1,
        has_more: false,
        entries: vec![hprof_engine::EntryInfo {
            index: 0,
            key: None,
            value: FieldValue::ObjectRef {
                id: 100,
                class_name: "Item".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }],
    };
    let chunks = CollectionChunks {
        total_count: 1,
        eager_page: Some(page),
        chunk_pages: HashMap::new(),
    };
    state.expansion.collection_chunks.insert(42, chunks);

    // Mark collection var as expanded
    let var_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
    state
        .expansion
        .expansion_phases
        .insert(var_path, ExpansionPhase::Expanded);

    // Mark entry 0 as expanded with fields
    let entry_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
        .collection_entry(CollectionId(42), EntryIdx(0))
        .build();
    state
        .expansion
        .expansion_phases
        .insert(entry_path.clone(), ExpansionPhase::Expanded);
    state.expansion.object_fields.insert(
        100,
        vec![FieldInfo {
            name: "child".to_string(),
            value: FieldValue::ObjectRef {
                id: 200,
                class_name: "Inner".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }],
    );

    // Path to field 0 of entry 0's object
    let field_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
        .collection_entry(CollectionId(42), EntryIdx(0))
        .field(FieldIdx(0))
        .build();

    let target = state.expand_target_at_path(&field_path);
    assert!(
        target.is_some(),
        "expand_target_at_path must resolve collection entry \
         child field; got None"
    );
    match target.unwrap() {
        ExpandTarget::Object(oid) => assert_eq!(oid, 200),
        other => panic!("expected Object(200), got {:?}", other),
    }

    // Also verify flat_items contains the field path
    let flat = state.flat_items();
    let has_field = flat
        .iter()
        .any(|c| matches!(c, RenderCursor::At(p) if *p == field_path));
    assert!(
        has_field,
        "flat_items must contain the field path;\n\
         flat_items: {:?}",
        flat
    );

    // collapsed_expandable_at on the field should find it
    let targets = state.collapsed_expandable_at(&field_path);
    assert_eq!(
        targets.len(),
        1,
        "should find 1 target for field;\n\
         field expansion_state: {:?}",
        state.expansion_state_for_path(&field_path)
    );
}

/// Realistic scenario from user's heap dump:
///
/// ```text
/// - HeapDumpFixture.runScenario() [frame 10]
///   + [0] FixtureOptions (oid=100)
///   + [1] ProfileSpec (oid=101)
///   + [2] Scenario01StackFrameTypes (oid=102)
///   + [3] UnixPath (oid=103)
///   - [4] ScenarioHandle (oid=400)
///     + cleanup: Lambda (oid=410)
///     + metrics: LinkedHashMap (oid=420, 7 entries)    ← collection
///     - roots: ArrayList (oid=430, 1 entry)            ← collection
///       - [0] Universe (oid=500)                       ← entry
///         + indirectCycle3: IndirectCycle3NodeA (oid=501)
///         + indirectCycle2: IndirectCycle2NodeA (oid=502)
///         + directCycle: DirectCycle (oid=503)
///         + enumValue: SampleEnum (oid=504)
///         + plainRoot: CustomWithoutStatic (oid=505)
///         + staticRoot: CustomWithStatic (oid=506)
///         + hugeWrapperLongs: EmptyList (oid=507)
///         + customMap: HashMap (oid=508, 20480 entries) ← collection
///         + wrapperStringSet: HashSet (oid=509)         ← collection-like
///         + wrapperLongDeque: ArrayDeque (oid=510)
///         + customLinkedList: LinkedList (oid=511, 20480)← collection
///         + wrapperInts: ArrayList (oid=512, 20480)     ← collection
///         + customArray: Object[] (oid=513, 4096)       ← collection
///         + mixedObjectArray: Object[] (oid=514, 2048)  ← collection
///         + primitiveArrays: PrimitiveArrays (oid=515)
///         + primitives: PrimitiveBox (oid=516)
///         + profileSpec: ProfileSpec (oid=517)
///   + [5] ArrayList (oid=105, 1 entries)               ← collection var
///   + [6] UnixPath (oid=106)
/// ```
///
/// Tests:
/// 1. Entry [0] in roots resolvable through collection field
/// 2. Children of Universe resolvable (mix of objects & collections)
/// 3. `collapsed_expandable_at` on entry [0] finds only non-collection
///    children (collections are skipped by design)
/// 4. `collapsed_expandable_at` on var [4] does NOT recurse into
///    collections (metrics, roots) and does NOT open roots' entries
/// 5. Collections (customMap etc.) are correctly identified as
///    Collection targets when cursor is directly on them
#[test]
fn scenario_expand_through_collection_field_into_entry_children() {
    use std::collections::HashMap;

    let frames = vec![make_frame(10)];
    let vars = vec![
        VariableInfo {
            index: 0,
            value: VariableValue::ObjectRef {
                id: 100,
                class_name: "FixtureOptions".to_string(),
                entry_count: None,
            },
        },
        VariableInfo {
            index: 1,
            value: VariableValue::ObjectRef {
                id: 101,
                class_name: "ProfileSpec".to_string(),
                entry_count: None,
            },
        },
        VariableInfo {
            index: 2,
            value: VariableValue::ObjectRef {
                id: 102,
                class_name: "Scenario01StackFrameTypes".to_string(),
                entry_count: None,
            },
        },
        VariableInfo {
            index: 3,
            value: VariableValue::ObjectRef {
                id: 103,
                class_name: "UnixPath".to_string(),
                entry_count: None,
            },
        },
        VariableInfo {
            index: 4,
            value: VariableValue::ObjectRef {
                id: 400,
                class_name: "ScenarioHandle".to_string(),
                entry_count: None,
            },
        },
        VariableInfo {
            index: 5,
            value: VariableValue::ObjectRef {
                id: 105,
                class_name: "ArrayList".to_string(),
                entry_count: Some(1),
            },
        },
        VariableInfo {
            index: 6,
            value: VariableValue::ObjectRef {
                id: 106,
                class_name: "UnixPath".to_string(),
                entry_count: None,
            },
        },
    ];
    let mut state = StackState::new(frames);
    state.vars.insert(10, vars);
    state.expanded.insert(10);

    // --- ScenarioHandle (oid=400) expanded ---
    state.expansion.object_fields.insert(
        400,
        vec![
            FieldInfo {
                name: "cleanup".to_string(),
                value: FieldValue::ObjectRef {
                    id: 410,
                    class_name: "Lambda".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "metrics".to_string(),
                value: FieldValue::ObjectRef {
                    id: 420,
                    class_name: "LinkedHashMap".to_string(),
                    entry_count: Some(7),
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "roots".to_string(),
                value: FieldValue::ObjectRef {
                    id: 430,
                    class_name: "ArrayList".to_string(),
                    entry_count: Some(1),
                    inline_value: None,
                },
            },
        ],
    );
    let var4_path = NavigationPathBuilder::new(FrameId(10), VarIdx(4)).build();
    state
        .expansion
        .expansion_phases
        .insert(var4_path.clone(), ExpansionPhase::Expanded);

    // --- roots (oid=430) collection open ---
    let roots_path = NavigationPathBuilder::new(FrameId(10), VarIdx(4))
        .field(FieldIdx(2))
        .build();
    state
        .expansion
        .expansion_phases
        .insert(roots_path.clone(), ExpansionPhase::Expanded);
    let roots_page = CollectionPage {
        offset: 0,
        total_count: 1,
        has_more: false,
        entries: vec![hprof_engine::EntryInfo {
            index: 0,
            key: None,
            value: FieldValue::ObjectRef {
                id: 500,
                class_name: "Universe".to_string(),
                entry_count: None,
                inline_value: None,
            },
        }],
    };
    state.expansion.collection_chunks.insert(
        430,
        CollectionChunks {
            total_count: 1,
            eager_page: Some(roots_page),
            chunk_pages: HashMap::new(),
        },
    );

    // --- Universe (oid=500) expanded in entry [0] ---
    let entry0_path = NavigationPathBuilder::new(FrameId(10), VarIdx(4))
        .field(FieldIdx(2))
        .collection_entry(CollectionId(430), EntryIdx(0))
        .build();
    state
        .expansion
        .expansion_phases
        .insert(entry0_path.clone(), ExpansionPhase::Expanded);
    state.expansion.object_fields.insert(
        500,
        vec![
            FieldInfo {
                name: "indirectCycle3".to_string(),
                value: FieldValue::ObjectRef {
                    id: 501,
                    class_name: "IndirectCycle3NodeA".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "indirectCycle2".to_string(),
                value: FieldValue::ObjectRef {
                    id: 502,
                    class_name: "IndirectCycle2NodeA".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "directCycle".to_string(),
                value: FieldValue::ObjectRef {
                    id: 503,
                    class_name: "DirectCycle".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "enumValue".to_string(),
                value: FieldValue::ObjectRef {
                    id: 504,
                    class_name: "SampleEnum".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "plainRoot".to_string(),
                value: FieldValue::ObjectRef {
                    id: 505,
                    class_name: "CustomWithoutStatic".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "staticRoot".to_string(),
                value: FieldValue::ObjectRef {
                    id: 506,
                    class_name: "CustomWithStatic".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "hugeWrapperLongs".to_string(),
                value: FieldValue::ObjectRef {
                    id: 507,
                    class_name: "EmptyList".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "customMap".to_string(),
                value: FieldValue::ObjectRef {
                    id: 508,
                    class_name: "HashMap".to_string(),
                    entry_count: Some(20480),
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "wrapperStringSet".to_string(),
                value: FieldValue::ObjectRef {
                    id: 509,
                    class_name: "HashSet".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "wrapperLongDeque".to_string(),
                value: FieldValue::ObjectRef {
                    id: 510,
                    class_name: "ArrayDeque".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "customLinkedList".to_string(),
                value: FieldValue::ObjectRef {
                    id: 511,
                    class_name: "LinkedList".to_string(),
                    entry_count: Some(20480),
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "wrapperInts".to_string(),
                value: FieldValue::ObjectRef {
                    id: 512,
                    class_name: "ArrayList".to_string(),
                    entry_count: Some(20480),
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "customArray".to_string(),
                value: FieldValue::ObjectRef {
                    id: 513,
                    class_name: "Object[]".to_string(),
                    entry_count: Some(4096),
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "mixedObjectArray".to_string(),
                value: FieldValue::ObjectRef {
                    id: 514,
                    class_name: "Object[]".to_string(),
                    entry_count: Some(2048),
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "primitiveArrays".to_string(),
                value: FieldValue::ObjectRef {
                    id: 515,
                    class_name: "PrimitiveArrays".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "primitives".to_string(),
                value: FieldValue::ObjectRef {
                    id: 516,
                    class_name: "PrimitiveBox".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "profileSpec".to_string(),
                value: FieldValue::ObjectRef {
                    id: 517,
                    class_name: "ProfileSpec".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
        ],
    );

    // =========================================================
    // TEST 1: entry [0] resolvable through collection field
    // =========================================================
    let target = state.expand_target_at_path(&entry0_path);
    match target {
        Some(ExpandTarget::Object(oid)) => assert_eq!(oid, 500),
        other => panic!("entry [0]: expected Object(500), got {:?}", other),
    }

    // =========================================================
    // TEST 2: child fields of Universe resolvable
    // =========================================================
    // indirectCycle3 = Field(0) → Object(501)
    let f0 = NavigationPathBuilder::new(FrameId(10), VarIdx(4))
        .field(FieldIdx(2))
        .collection_entry(CollectionId(430), EntryIdx(0))
        .field(FieldIdx(0))
        .build();
    match state.expand_target_at_path(&f0) {
        Some(ExpandTarget::Object(oid)) => assert_eq!(oid, 501),
        other => panic!("Field(0): expected Object(501), got {:?}", other),
    }
    // customMap = Field(7) → Collection(508, 20480)
    let f7 = NavigationPathBuilder::new(FrameId(10), VarIdx(4))
        .field(FieldIdx(2))
        .collection_entry(CollectionId(430), EntryIdx(0))
        .field(FieldIdx(7))
        .build();
    match state.expand_target_at_path(&f7) {
        Some(ExpandTarget::Collection(cid, ec)) => {
            assert_eq!(cid, 508);
            assert_eq!(ec, 20480);
        }
        other => panic!(
            "Field(7) customMap: expected Collection(508, 20480), \
             got {:?}",
            other
        ),
    }
    // profileSpec = Field(16) → Object(517)
    let f16 = NavigationPathBuilder::new(FrameId(10), VarIdx(4))
        .field(FieldIdx(2))
        .collection_entry(CollectionId(430), EntryIdx(0))
        .field(FieldIdx(16))
        .build();
    match state.expand_target_at_path(&f16) {
        Some(ExpandTarget::Object(oid)) => assert_eq!(oid, 517),
        other => panic!("Field(16): expected Object(517), got {:?}", other),
    }

    // =========================================================
    // TEST 3: collapsed_expandable_at on entry [0] finds only
    //         non-collection children (collections are skipped)
    // =========================================================
    let child_targets = state.collapsed_expandable_at(&entry0_path);
    // 17 fields total, 6 are collections (customMap, customLinkedList,
    // wrapperInts, customArray, mixedObjectArray + wrapperStringSet has
    // entry_count: None so it's NOT a collection target).
    // Collections: fields 7,10,11,12,13 = 5 collections.
    // Non-collection ObjectRefs: 17 - 5 = 12
    let collection_count = child_targets
        .iter()
        .filter(|(t, _)| matches!(t, ExpandTarget::Collection(..)))
        .count();
    assert_eq!(
        collection_count, 0,
        "collections must be skipped in descendant search"
    );
    let object_count = child_targets
        .iter()
        .filter(|(t, _)| matches!(t, ExpandTarget::Object(..)))
        .count();
    assert_eq!(
        object_count,
        12,
        "12 non-collection ObjectRef children expected;\n\
         got: {:?}",
        child_targets
            .iter()
            .map(|(t, p)| format!("{:?} @ {:?}", t, p))
            .collect::<Vec<_>>()
    );

    // =========================================================
    // TEST 4: collapsed_expandable_at on var[4] does NOT open
    //         collection children (metrics, roots) or their entries
    // =========================================================
    let var4_targets = state.collapsed_expandable_at(&var4_path);
    // ScenarioHandle has 3 fields: cleanup(obj), metrics(coll),
    // roots(coll). Only cleanup is a non-collection ObjectRef.
    // metrics and roots are skipped (Collection targets).
    // The search does NOT recurse into roots' entries.
    let var4_oids: Vec<u64> = var4_targets
        .iter()
        .filter_map(|(t, _)| match t {
            ExpandTarget::Object(oid) => Some(*oid),
            _ => None,
        })
        .collect();
    assert_eq!(
        var4_oids,
        vec![410],
        "only cleanup (oid=410) should be found under var[4];\n\
         got: {:?}",
        var4_targets
            .iter()
            .map(|(t, p)| format!("{:?} @ {:?}", t, p))
            .collect::<Vec<_>>()
    );

    // =========================================================
    // TEST 5: flat_items contains all expected paths
    // =========================================================
    let flat = state.flat_items();
    assert!(
        flat.iter()
            .any(|c| matches!(c, RenderCursor::At(p) if *p == entry0_path)),
        "flat_items must contain entry [0]"
    );
    assert!(
        flat.iter()
            .any(|c| matches!(c, RenderCursor::At(p) if *p == f0)),
        "flat_items must contain indirectCycle3 field"
    );
    assert!(
        flat.iter()
            .any(|c| matches!(c, RenderCursor::At(p) if *p == f7)),
        "flat_items must contain customMap field"
    );
    assert!(
        flat.iter()
            .any(|c| matches!(c, RenderCursor::At(p) if *p == f16)),
        "flat_items must contain profileSpec field"
    );
}
