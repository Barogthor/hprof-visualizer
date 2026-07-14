use hprof_api::{
    CollectionBrowser, CollectionPage, EngineMetrics, EntryInfo, FieldInfo, FieldValue, FrameInfo,
    LineNumber, NavigationEngine, ObjectInspector, ThreadInfo, ThreadNavigation, ThreadState,
    VariableInfo,
};
use std::collections::HashMap;
use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

use super::*;
use crate::app::spawner::{JobHandle, JobPriority, ManualSpawner};
use crate::keymap::Keymap;

fn cursor_ends_with_collection_entry(cursor: &RenderCursor) -> bool {
    matches!(cursor, RenderCursor::At(p)
        if matches!(p.segments().last(), Some(PathSegment::CollectionEntry(..))))
}

fn cursor_ends_with_static_field(cursor: &RenderCursor) -> bool {
    matches!(cursor, RenderCursor::At(p)
        if matches!(p.segments().last(), Some(PathSegment::StaticField(..))))
}

fn cursor_is_chunk_section(cursor: &RenderCursor) -> bool {
    matches!(cursor, RenderCursor::ChunkSection(..))
}

fn cursor_chunk_section_offset(cursor: &RenderCursor) -> Option<usize> {
    if let RenderCursor::ChunkSection(_, off) = cursor {
        Some(off.0)
    } else {
        None
    }
}

fn cursor_is_collection_entry_field(cursor: &RenderCursor) -> bool {
    if let RenderCursor::At(p) = cursor {
        let segs = p.segments();
        let last_is_field = matches!(segs.last(), Some(PathSegment::Field(..)));
        let has_coll_entry = segs
            .iter()
            .any(|s| matches!(s, PathSegment::CollectionEntry(..)));
        return last_is_field && has_coll_entry;
    }
    false
}

fn cursor_collection_entry_ids(cursor: &RenderCursor) -> Option<(u64, usize)> {
    if let RenderCursor::At(p) = cursor
        && let Some(PathSegment::CollectionEntry(cid, eidx)) = p.segments().last()
    {
        return Some((cid.0, eidx.0));
    }
    None
}

fn make_pin_key_var(
    thread_id: u32,
    thread_name: &str,
    frame_id: u64,
    var_idx: usize,
) -> crate::favorites::PinKey {
    crate::favorites::PinKey {
        thread_id: ThreadId(thread_id),
        thread_name: thread_name.to_string(),
        nav_path: NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx)).build(),
    }
}

fn make_pin_key_field(
    thread_id: u32,
    thread_name: &str,
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
) -> crate::favorites::PinKey {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    crate::favorites::PinKey {
        thread_id: ThreadId(thread_id),
        thread_name: thread_name.to_string(),
        nav_path: b.build(),
    }
}

fn make_pin_key_coll_entry(
    thread_id: u32,
    thread_name: &str,
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
    collection_id: u64,
    entry_index: usize,
) -> crate::favorites::PinKey {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    let b = b.collection_entry(CollectionId(collection_id), EntryIdx(entry_index));
    crate::favorites::PinKey {
        thread_id: ThreadId(thread_id),
        thread_name: thread_name.to_string(),
        nav_path: b.build(),
    }
}

#[allow(clippy::too_many_arguments)]
fn make_pin_key_coll_entry_field(
    thread_id: u32,
    thread_name: &str,
    frame_id: u64,
    var_idx: usize,
    field_path: &[usize],
    collection_id: u64,
    entry_index: usize,
    obj_field_path: &[usize],
) -> crate::favorites::PinKey {
    let mut b = NavigationPathBuilder::new(FrameId(frame_id), VarIdx(var_idx));
    for &fi in field_path {
        b = b.field(FieldIdx(fi));
    }
    let mut b = b.collection_entry(CollectionId(collection_id), EntryIdx(entry_index));
    for &fi in obj_field_path {
        b = b.field(FieldIdx(fi));
    }
    crate::favorites::PinKey {
        thread_id: ThreadId(thread_id),
        thread_name: thread_name.to_string(),
        nav_path: b.build(),
    }
}

struct StubEngine {
    threads: Vec<ThreadInfo>,
    frames: Vec<FrameInfo>,
    frames_by_thread: HashMap<u32, Vec<FrameInfo>>,
    vars_by_frame: HashMap<u64, Vec<VariableInfo>>,
    expand_results: HashMap<u64, Option<Vec<FieldInfo>>>,
    class_by_object: HashMap<u64, u64>,
    static_by_class: HashMap<u64, Vec<FieldInfo>>,
    cancel_walker_calls: std::sync::Mutex<Vec<u64>>,
    spawn_walker_calls: std::sync::Mutex<Vec<u64>>,
    get_stack_frames_call_count: std::sync::Mutex<usize>,
    /// Progress reported by `walker_progress`, per collection id. Interior
    /// mutability so a test can move a walker forward — and back to `None` when
    /// it finishes — through the `Arc<StubEngine>` the app holds.
    walker_progress: std::sync::Mutex<HashMap<u64, usize>>,
    /// Engine-level warnings returned by `warnings()`.
    warnings: Vec<String>,
}

impl StubEngine {
    fn with_threads(names: &[&str]) -> Self {
        Self {
            threads: names
                .iter()
                .enumerate()
                .map(|(i, &n)| ThreadInfo {
                    thread_serial: (i + 1) as u32,
                    name: n.to_string(),
                    state: ThreadState::Unknown,
                })
                .collect(),
            frames: vec![],
            frames_by_thread: HashMap::new(),
            vars_by_frame: HashMap::new(),
            expand_results: HashMap::new(),
            class_by_object: HashMap::new(),
            static_by_class: HashMap::new(),
            cancel_walker_calls: std::sync::Mutex::new(Vec::new()),
            spawn_walker_calls: std::sync::Mutex::new(Vec::new()),
            get_stack_frames_call_count: std::sync::Mutex::new(0),
            walker_progress: std::sync::Mutex::new(HashMap::new()),
            warnings: Vec::new(),
        }
    }

    fn with_threads_and_frames(names: &[&str], frames: Vec<FrameInfo>) -> Self {
        let mut s = Self::with_threads(names);
        s.frames = frames;
        s
    }

    fn with_thread_specific_frames(names: &[&str], by_thread: &[(u32, Vec<FrameInfo>)]) -> Self {
        let mut s = Self::with_threads(names);
        s.frames_by_thread = by_thread
            .iter()
            .map(|(serial, frames)| (*serial, frames.clone()))
            .collect();
        s
    }

    fn with_vars(mut self, frame_id: u64, vars: Vec<VariableInfo>) -> Self {
        self.vars_by_frame.insert(frame_id, vars);
        self
    }

    fn with_expand(mut self, oid: u64, fields: Option<Vec<FieldInfo>>) -> Self {
        self.expand_results.insert(oid, fields);
        self
    }

    fn with_class_of(mut self, object_id: u64, class_id: u64) -> Self {
        self.class_by_object.insert(object_id, class_id);
        self
    }

    fn with_static_fields(mut self, class_id: u64, fields: Vec<FieldInfo>) -> Self {
        self.static_by_class.insert(class_id, fields);
        self
    }

    /// Collection ids passed to `cancel_walker`, in call order.
    fn cancel_walker_calls(&self) -> Vec<u64> {
        self.cancel_walker_calls.lock().unwrap().clone()
    }

    /// Collection ids passed to `spawn_walker`, in call order.
    fn spawn_walker_calls(&self) -> Vec<u64> {
        self.spawn_walker_calls.lock().unwrap().clone()
    }

    /// Number of times `get_stack_frames` has been called (TUI-17).
    fn get_stack_frames_calls(&self) -> usize {
        *self.get_stack_frames_call_count.lock().unwrap()
    }

    /// Sets (or clears, with `None`) the progress reported for `collection_id`.
    ///
    /// Takes `&self`: the app owns the engine behind an `Arc`, so a test drives
    /// a walk forward — and its `Some → None` completion edge — through this.
    fn set_walker_progress(&self, collection_id: u64, progress: Option<usize>) {
        let mut map = self.walker_progress.lock().unwrap();
        match progress {
            Some(p) => map.insert(collection_id, p),
            None => map.remove(&collection_id),
        };
    }

    /// Appends an engine warning after construction.
    fn push_warning(&mut self, msg: &str) {
        self.warnings.push(msg.to_string());
    }

    /// Sets the engine load warnings (builder style).
    fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
    }
}

impl ThreadNavigation for StubEngine {
    fn list_threads(&self) -> Vec<ThreadInfo> {
        self.threads.clone()
    }
    fn select_thread(&self, serial: u32) -> Option<ThreadInfo> {
        self.threads
            .iter()
            .find(|t| t.thread_serial == serial)
            .cloned()
    }
    fn get_stack_frames(&self, thread_serial: u32) -> Vec<FrameInfo> {
        *self.get_stack_frames_call_count.lock().unwrap() += 1;
        self.frames_by_thread
            .get(&thread_serial)
            .cloned()
            .unwrap_or_else(|| self.frames.clone())
    }
    fn get_local_variables(&self, frame_id: u64) -> Vec<VariableInfo> {
        self.vars_by_frame
            .get(&frame_id)
            .cloned()
            .unwrap_or_default()
    }
}

impl ObjectInspector for StubEngine {
    fn expand_object(&self, oid: u64) -> Option<std::sync::Arc<[FieldInfo]>> {
        if let Some(result) = self.expand_results.get(&oid) {
            return result.clone().map(std::sync::Arc::from);
        }
        Some(std::sync::Arc::from(vec![
            FieldInfo {
                name: "x".to_string(),
                value: FieldValue::Int(42),
            },
            FieldInfo {
                name: "child".to_string(),
                value: FieldValue::ObjectRef {
                    id: 999,
                    class_name: "Child".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
        ]))
    }
    fn class_of_object(&self, object_id: u64) -> Option<u64> {
        self.class_by_object.get(&object_id).copied()
    }
    fn get_static_fields(&self, class_object_id: u64) -> Vec<FieldInfo> {
        self.static_by_class
            .get(&class_object_id)
            .cloned()
            .unwrap_or_default()
    }
    fn resolve_string(&self, _: u64) -> Option<String> {
        Some("value".to_string())
    }
}

impl CollectionBrowser for StubEngine {
    fn get_page(&self, collection_id: u64, offset: usize, limit: usize) -> Option<CollectionPage> {
        match collection_id {
            888 => {
                let total: u64 = 250;
                let end = (offset + limit).min(total as usize);
                let entries = (offset..end)
                    .map(|i| EntryInfo {
                        index: i,
                        key: None,
                        value: FieldValue::Int(i as i32),
                    })
                    .collect();
                Some(CollectionPage {
                    entries,
                    total_count: total,
                    offset,
                    has_more: end < total as usize,
                })
            }
            889 => {
                let total: u64 = 3;
                let end = (offset + limit).min(total as usize);
                let entries = (offset..end)
                    .map(|i| EntryInfo {
                        index: i,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 700 + i as u64,
                            class_name: "SomeItem".to_string(),
                            entry_count: None,
                            inline_value: None,
                        },
                    })
                    .collect();
                Some(CollectionPage {
                    entries,
                    total_count: total,
                    offset,
                    has_more: end < total as usize,
                })
            }
            890 => {
                let total: u64 = 1;
                let end = (offset + limit).min(total as usize);
                let entries = (offset..end)
                    .map(|i| EntryInfo {
                        index: i,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 888,
                            class_name: "Object[]".to_string(),
                            entry_count: Some(250),
                            inline_value: None,
                        },
                    })
                    .collect();
                Some(CollectionPage {
                    entries,
                    total_count: total,
                    offset,
                    has_more: end < total as usize,
                })
            }
            891 => {
                let total: u64 = 1;
                let end = (offset + limit).min(total as usize);
                let entries = (offset..end)
                    .map(|i| EntryInfo {
                        index: i,
                        key: None,
                        value: FieldValue::ObjectRef {
                            id: 777,
                            class_name: "ArrayList".to_string(),
                            entry_count: Some(0),
                            inline_value: None,
                        },
                    })
                    .collect();
                Some(CollectionPage {
                    entries,
                    total_count: total,
                    offset,
                    has_more: end < total as usize,
                })
            }
            _ => None,
        }
    }

    fn spawn_walker(&self, collection_id: u64) {
        self.spawn_walker_calls.lock().unwrap().push(collection_id);
    }

    fn cancel_walker(&self, collection_id: u64) {
        self.cancel_walker_calls.lock().unwrap().push(collection_id);
    }

    fn walker_progress(&self, collection_id: u64) -> Option<usize> {
        self.walker_progress
            .lock()
            .unwrap()
            .get(&collection_id)
            .copied()
    }
}

impl EngineMetrics for StubEngine {
    fn memory_used(&self) -> usize {
        0
    }
    fn memory_budget(&self) -> u64 {
        u64::MAX
    }
    fn skeleton_bytes(&self) -> usize {
        0
    }
    fn cache_bytes(&self) -> usize {
        0
    }
    fn indexing_ratio(&self) -> f64 {
        100.0
    }
    fn is_fully_indexed(&self) -> bool {
        true
    }
    fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

impl NavigationEngine for StubEngine {}

fn make_frame(frame_id: u64) -> FrameInfo {
    FrameInfo {
        frame_id,
        method_name: "run".to_string(),
        class_name: "Thread".to_string(),
        source_file: "Thread.java".to_string(),
        line: LineNumber::Line(1),
        has_variables: false,
    }
}

fn make_obj_var(index: usize, object_id: u64) -> VariableInfo {
    VariableInfo {
        index,
        value: FieldValue::ObjectRef {
            id: object_id,
            class_name: "Object".to_string(),
            entry_count: None,
            inline_value: None,
        },
    }
}

fn make_favorite_item(thread_name: &str, frame_id: u64) -> crate::favorites::PinnedItem {
    make_favorite_item_with_tid(1, thread_name, frame_id)
}

fn make_favorite_item_with_tid(
    thread_id: u32,
    thread_name: &str,
    frame_id: u64,
) -> crate::favorites::PinnedItem {
    crate::favorites::PinnedItem {
        thread_name: thread_name.to_string(),
        frame_label: "Thread.run()".to_string(),
        item_label: "var[0]".to_string(),
        snapshot: crate::favorites::PinnedSnapshot::Primitive {
            value_label: "42".to_string(),
        },
        local_collapsed: HashSet::new(),
        hidden_fields: HashSet::new(),
        show_hidden: false,
        key: make_pin_key_var(thread_id, thread_name, frame_id, 0),
    }
}

use std::sync::Arc;

/// Builds an app whose background work is driven manually. Returns the app
/// and the spawner so a test can `release_all()` then `poll_*` with no sleep.
fn app_with_manual_spawner(engine: StubEngine) -> (App<StubEngine>, Arc<ManualSpawner>) {
    let spawner = Arc::new(ManualSpawner::new());
    let app = App::with_spawner(
        engine,
        "test.hprof".to_string(),
        Keymap::default(),
        spawner.clone(),
    );
    (app, spawner)
}

/// Deterministically drains all queued jobs and grafts every result by running
/// the REAL `poll_cycle` — the same ordering production uses, instead of a
/// hand-replicated one. Bounded by an iteration counter so a fixed-point bug
/// fails loudly instead of hanging (R1, R4).
fn drain(app: &mut App<StubEngine>, spawner: &ManualSpawner) {
    for _ in 0..1000 {
        spawner.release_all();
        app.poll_cycle();
        if spawner.queued_len() == 0
            && app.async_ops.pending_pages.is_empty()
            && app.async_ops.pending_expansions.is_empty()
            && !app
                .pending_navigation
                .as_ref()
                .is_some_and(|p| p.awaited == AwaitedResource::Continue)
        {
            return;
        }
    }
    panic!("drain: no fixed point after 1000 iterations — a job keeps enqueuing work");
}

/// Backdates every in-flight expansion and page past
/// [`EXPANSION_LOADING_THRESHOLD`], so the next poll marks its node `Loading`
/// without a sleep.
fn cross_loading_threshold(app: &mut App<StubEngine>) {
    let past = std::time::Instant::now()
        - EXPANSION_LOADING_THRESHOLD
        - std::time::Duration::from_millis(10);
    for pe in app.async_ops.pending_expansions.values_mut() {
        pe.started = past;
    }
    for pp in app.async_ops.pending_pages.values_mut() {
        pp.started = past;
    }
}

fn make_coll_entry_favorite_item(
    thread_name: &str,
    frame_id: u64,
    var_idx: usize,
    collection_id: u64,
    entry_index: usize,
) -> crate::favorites::PinnedItem {
    crate::favorites::PinnedItem {
        thread_name: thread_name.to_string(),
        frame_label: "Thread.run()".to_string(),
        item_label: "var[0][i]".to_string(),
        snapshot: crate::favorites::PinnedSnapshot::Primitive {
            value_label: "42".to_string(),
        },
        local_collapsed: HashSet::new(),
        hidden_fields: HashSet::new(),
        show_hidden: false,
        key: make_pin_key_coll_entry(
            1,
            thread_name,
            frame_id,
            var_idx,
            &[],
            collection_id,
            entry_index,
        ),
    }
}

fn make_field_favorite_item(
    thread_name: &str,
    frame_id: u64,
    var_idx: usize,
    field_path: Vec<usize>,
) -> crate::favorites::PinnedItem {
    crate::favorites::PinnedItem {
        thread_name: thread_name.to_string(),
        frame_label: "Thread.run()".to_string(),
        item_label: "var[0].field".to_string(),
        snapshot: crate::favorites::PinnedSnapshot::Primitive {
            value_label: "42".to_string(),
        },
        local_collapsed: HashSet::new(),
        hidden_fields: HashSet::new(),
        show_hidden: false,
        key: make_pin_key_field(1, thread_name, frame_id, var_idx, &field_path),
    }
}

#[test]
fn manual_spawner_gates_object_expansion_until_released() {
    use crate::app::spawner::ManualSpawner;
    use std::sync::Arc;
    let spawner = Arc::new(ManualSpawner::new());
    let frames = vec![make_frame(10)];
    let vars = vec![make_obj_var(0, 42)];
    let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
    let mut app = App::with_spawner(
        engine,
        "t.hprof".to_string(),
        Keymap::default(),
        spawner.clone(),
    );
    // Reuse the object_expansion module's setup: enter the stack, expand
    // frame 10, and move the cursor onto the ObjectRef var (object 42) —
    // without pressing Enter, which would already start the expansion.
    app.handle_input(InputEvent::Enter); // → StackFrames
    app.handle_input(InputEvent::Enter); // expand frame 10
    app.handle_input(InputEvent::Down); // → OnVar{0,0} (ObjectRef 42)
    let oid = 42u64;
    let path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();

    app.start_object_expansion(oid, path.clone(), JobPriority::Interactive);
    app.poll_expansions();
    assert!(
        app.async_ops.pending_expansions.contains_key(&path),
        "expansion stays pending until the manual spawner releases it"
    );

    assert!(spawner.release_next(), "one job was queued");
    app.poll_expansions();
    assert!(
        !app.async_ops.pending_expansions.contains_key(&path),
        "expansion completes after release + poll"
    );
}

mod construction {
    //! Tests that `App::new` initialises correctly with zero or several threads.
    use super::*;

    #[test]
    fn app_new_builds_without_panic_with_zero_threads() {
        let engine = StubEngine::with_threads(&[]);
        let app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        assert_eq!(app.focus, Focus::ThreadList);
        assert_eq!(app.thread_list.selected_serial(), None);
        assert_eq!(app.thread_count, 0);
    }

    #[test]
    fn app_seeds_warning_log_from_engine_load_warnings() {
        let engine = StubEngine::with_threads(&["main"])
            .with_warnings(vec!["orphan class id 7".into(), "truncated frame".into()]);
        let app = App::new(engine, "dump.hprof".into(), Keymap::default());
        assert_eq!(app.warnings.count(), 2);
    }

    #[test]
    fn app_new_builds_without_panic_with_three_threads() {
        let engine = StubEngine::with_threads(&["main", "worker-1", "worker-2"]);
        let app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        assert_eq!(app.thread_list.selected_serial(), Some(1));
        assert_eq!(app.thread_count, 3);
    }
}

mod thread_navigation {
    //! Tests for thread-list navigation: movement, enter, back, search filter (activation,
    //! char input, backspace, Esc single/double, filter persistence).
    use super::*;

    #[test]
    fn handle_input_down_in_thread_list_updates_selection() {
        let engine = StubEngine::with_threads(&["main", "worker-1", "worker-2"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Down);
        assert_eq!(app.thread_list.selected_serial(), Some(2));
    }

    #[test]
    fn handle_input_search_activate_sets_search_active() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::SearchActivate);
        assert!(app.thread_list.is_search_active());
    }

    #[test]
    fn input_mode_is_normal_before_search_activates() {
        let engine = StubEngine::with_threads(&["main"]);
        let app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    #[test]
    fn input_mode_is_text_entry_while_searching_the_thread_list() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::SearchActivate);
        assert_eq!(app.input_mode(), InputMode::TextEntry);
    }

    /// R1a: `Tab` moves focus without deactivating the search. The mode must
    /// follow the focus, otherwise the whole app stays in text entry and the
    /// bound letters go dead in the stack panel.
    ///
    /// `Tab` only moves focus away from the thread list when a stack is
    /// already open (see `tab_from_thread_list_with_search_active_moves_to_stack_frames`),
    /// so a stack is opened first and focus is reset to `ThreadList` to
    /// simulate returning to it, mirroring that existing test's setup.
    #[test]
    fn tab_during_search_leaves_text_entry_mode() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → StackFrames, stack_state = Some(...)
        app.focus = Focus::ThreadList; // simulate returning to thread list
        app.handle_input(InputEvent::SearchActivate);
        assert_eq!(app.input_mode(), InputMode::TextEntry);

        app.handle_input(InputEvent::Tab);

        assert!(
            app.thread_list.is_search_active(),
            "Tab must not deactivate the search — the mode must depend on focus too"
        );
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    #[test]
    fn handle_input_search_char_appends_to_filter_query() {
        let engine = StubEngine::with_threads(&["main", "worker"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::SearchActivate);
        app.handle_input(InputEvent::SearchChar('w'));
        app.handle_input(InputEvent::SearchChar('o'));
        assert_eq!(app.thread_list.filter(), "wo");
        assert_eq!(app.thread_list.filtered_count(), 1);
    }

    #[test]
    fn thread_list_search_bar_visible_when_filter_active_not_in_input_mode() {
        let engine = StubEngine::with_threads(&["main", "worker"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        app.handle_input(InputEvent::SearchActivate);
        app.handle_input(InputEvent::SearchChar('w'));
        app.handle_input(InputEvent::Escape);

        assert!(!app.thread_list.filter().is_empty());
        assert!(!app.thread_list.is_search_active());
    }

    #[test]
    fn search_backspace_uses_pop_for_utf8_safety() {
        let engine = StubEngine::with_threads(&["main", "worker"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        app.handle_input(InputEvent::SearchActivate);
        app.handle_input(InputEvent::SearchChar('é'));
        app.handle_input(InputEvent::SearchBackspace);

        assert_eq!(app.thread_list.filter(), "");
    }

    #[test]
    fn thread_list_esc_in_search_mode_preserves_filter() {
        let engine = StubEngine::with_threads(&["main", "worker"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::SearchActivate);
        app.handle_input(InputEvent::SearchChar('w'));
        app.handle_input(InputEvent::Escape);
        assert!(!app.thread_list.is_search_active());
        assert_eq!(app.thread_list.filter(), "w");
        assert_eq!(app.thread_list.filtered_count(), 1);
    }

    #[test]
    fn thread_list_second_esc_clears_filter() {
        let engine = StubEngine::with_threads(&["main", "worker"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::SearchActivate);
        app.handle_input(InputEvent::SearchChar('w'));
        app.handle_input(InputEvent::Escape);

        app.handle_input(InputEvent::Escape);

        assert!(!app.thread_list.is_search_active());
        assert_eq!(app.thread_list.filter(), "");
        assert_eq!(app.thread_list.filtered_count(), 2);
    }

    #[test]
    fn handle_input_enter_in_thread_list_loads_frames_and_transitions_to_stack_frames() {
        let frames = vec![make_frame(10), make_frame(20)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter);
        assert_eq!(app.focus, Focus::StackFrames);
        let ss = app.stack_state.as_ref().expect("stack_state must be Some");
        assert_eq!(ss.selected_frame_id(), Some(10));
    }

    #[test]
    fn thread_list_enter_in_search_mode_deactivates_input_keeps_filter() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main", "worker"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        app.handle_input(InputEvent::SearchActivate);
        app.handle_input(InputEvent::SearchChar('w'));
        app.handle_input(InputEvent::Enter);

        assert_eq!(app.focus, Focus::StackFrames);
        assert!(!app.thread_list.is_search_active());
        assert_eq!(app.thread_list.filter(), "w");
    }

    #[test]
    fn thread_list_esc_routing_does_not_clear_filter_from_other_focus() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main", "worker"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        app.handle_input(InputEvent::SearchActivate);
        app.handle_input(InputEvent::SearchChar('w'));
        app.handle_input(InputEvent::Escape);
        assert_eq!(app.thread_list.filter(), "w");

        app.handle_input(InputEvent::Enter);
        assert_eq!(app.focus, Focus::StackFrames);

        app.handle_input(InputEvent::Escape);

        assert_eq!(app.focus, Focus::ThreadList);
        assert_eq!(app.thread_list.filter(), "w");
    }

    #[test]
    fn app_new_captures_thread_count_without_repeated_list_calls() {
        let engine = StubEngine::with_threads(&["a", "b", "c"]);
        let app = App::new(engine, "x.hprof".to_string(), Keymap::default());
        assert_eq!(app.thread_count, 3);
    }

    #[test]
    fn handle_input_enter_with_no_selected_thread_does_not_transition() {
        let engine = StubEngine::with_threads(&[]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter);
        assert_eq!(app.focus, Focus::ThreadList);
        assert!(app.stack_state.is_none());
    }

    #[test]
    fn esc_from_stack_frames_to_thread_list_preserves_filter() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main", "worker"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        app.handle_input(InputEvent::SearchActivate);
        app.handle_input(InputEvent::SearchChar('w'));
        app.handle_input(InputEvent::Escape);
        app.handle_input(InputEvent::Enter);
        assert_eq!(app.focus, Focus::StackFrames);

        app.handle_input(InputEvent::Escape);

        assert_eq!(app.focus, Focus::ThreadList);
        assert_eq!(app.thread_list.filter(), "w");
    }

    /// Navigation keys behave identically whether search is active or not — the
    /// invariant that `thread_list_*_input`'s dedup preserves.
    #[test]
    fn thread_list_navigation_keys_behave_identically_in_both_modes() {
        for search_active in [false, true] {
            let engine = StubEngine::with_threads(&["alpha", "beta", "gamma"]);
            let (mut app, _spawner) = app_with_manual_spawner(engine);
            if search_active {
                app.handle_input(InputEvent::SearchActivate);
            }
            app.handle_input(InputEvent::Down);
            let after_down = app.thread_list.selected_serial();
            app.handle_input(InputEvent::End);
            let after_end = app.thread_list.selected_serial();
            app.handle_input(InputEvent::Home);
            let after_home = app.thread_list.selected_serial();

            assert_ne!(
                after_down, after_home,
                "Down moves (search={search_active})"
            );
            assert_ne!(after_end, after_home, "End moves (search={search_active})");
            assert_eq!(
                after_home,
                Some(1),
                "Home returns to the first thread (search={search_active})"
            );
        }
    }
}

mod stack_navigation {
    //! Tests for stack-frame navigation: Up/Down, Enter expand/collapse, Esc back,
    //! initial `stack_state`, and automatic preview update on thread change.
    use super::*;

    #[test]
    fn handle_input_up_down_in_stack_frames_moves_cursor() {
        let frames = vec![make_frame(10), make_frame(20), make_frame(30)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Down);
        assert_eq!(
            app.stack_state.as_ref().unwrap().selected_frame_id(),
            Some(20)
        );
        app.handle_input(InputEvent::Up);
        assert_eq!(
            app.stack_state.as_ref().unwrap().selected_frame_id(),
            Some(10)
        );
    }

    #[test]
    fn handle_input_enter_in_stack_frames_expands_then_collapses() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → StackFrames, Enter on collapsed frame → expands
        app.handle_input(InputEvent::Enter);
        assert!(app.stack_state.as_ref().unwrap().is_expanded(10));
        // Enter on expanded frame → collapses
        app.handle_input(InputEvent::Enter);
        assert!(!app.stack_state.as_ref().unwrap().is_expanded(10));
    }

    #[test]
    fn handle_input_escape_in_stack_frames_returns_to_thread_list_preserving_state() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter);
        assert_eq!(app.focus, Focus::StackFrames);
        app.handle_input(InputEvent::Escape);
        assert_eq!(app.focus, Focus::ThreadList);
        assert!(
            app.stack_state.is_some(),
            "Esc preserves stack_state for re-entry"
        );
    }

    #[test]
    fn stack_state_is_none_on_construction() {
        let engine = StubEngine::with_threads(&["main"]);
        let app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        assert!(app.stack_state.is_none());
    }

    #[test]
    fn app_new_initializes_stack_preview_for_selected_thread() {
        let engine = StubEngine::with_thread_specific_frames(
            &["main", "worker"],
            &[(1, vec![make_frame(10)]), (2, vec![make_frame(20)])],
        );
        let app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        assert_eq!(app.focus, Focus::ThreadList);
        assert!(app.stack_state.is_none());
        assert_eq!(app.preview_stack_state.selected_frame_id(), Some(10));
    }

    #[test]
    fn moving_thread_selection_updates_stack_preview_without_enter() {
        let engine = StubEngine::with_thread_specific_frames(
            &["main", "worker"],
            &[(1, vec![make_frame(10)]), (2, vec![make_frame(20)])],
        );
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Down);
        assert_eq!(app.focus, Focus::ThreadList);
        assert!(app.stack_state.is_none());
        // TUI-17: preview refresh is now debounced through run_loop rather than
        // performed synchronously in the handler — simulate the debounce window
        // having elapsed and drive the refresh explicitly.
        app.preview_dirty_since = Some(Instant::now() - Duration::from_millis(100));
        app.maybe_refresh_preview();
        assert_eq!(app.preview_stack_state.selected_frame_id(), Some(20));
    }

    #[test]
    fn rapid_selection_moves_do_not_refresh_preview_each_keystroke() {
        let engine = StubEngine::with_threads(&["a", "b", "c", "d", "e"]);
        let mut app = App::new(engine, "t.hprof".to_string(), Keymap::default());
        let before = app.engine.get_stack_frames_calls();

        for _ in 0..10 {
            app.handle_input(InputEvent::Down);
        }

        // No synchronous refresh happened inside the handler.
        assert_eq!(
            app.engine.get_stack_frames_calls(),
            before,
            "moving the selection must not call get_stack_frames synchronously"
        );
        assert!(
            app.preview_dirty_since.is_some(),
            "the preview must be marked dirty"
        );
    }

    #[test]
    fn preview_refreshes_once_after_debounce_window() {
        let engine = StubEngine::with_threads(&["a", "b", "c"]);
        let mut app = App::new(engine, "t.hprof".to_string(), Keymap::default());
        let before = app.engine.get_stack_frames_calls();

        for _ in 0..5 {
            app.handle_input(InputEvent::Down);
        }
        // Simulate the debounce window having elapsed.
        app.preview_dirty_since = Some(Instant::now() - Duration::from_millis(100));
        app.maybe_refresh_preview();

        assert_eq!(app.engine.get_stack_frames_calls(), before + 1);
        assert!(
            app.preview_dirty_since.is_none(),
            "dirty flag cleared after refresh"
        );
    }

    #[test]
    fn variable_value_variants_accessible_via_hprof_api() {
        let v = FieldValue::Null;
        assert_eq!(v, FieldValue::Null);
    }

    #[test]
    fn c_key_on_collapsed_frame_expands_it() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → Focus::StackFrames
        assert!(!app.stack_state.as_ref().unwrap().is_expanded(10));

        app.handle_input(InputEvent::BatchExpand);

        assert!(
            app.stack_state.as_ref().unwrap().is_expanded(10),
            "c should expand a collapsed frame"
        );
    }

    #[test]
    fn c_key_on_expanded_frame_with_object_var_triggers_pending_expansion() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vec![make_obj_var(0, 42)]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → Focus::StackFrames
        app.handle_input(InputEvent::BatchExpand); // expand frame
        assert!(app.stack_state.as_ref().unwrap().is_expanded(10));
        app.handle_input(InputEvent::Down); // cursor → Frame(10)/Var(0)
        app.async_ops.pending_expansions.clear(); // clear any from prior expand

        app.handle_input(InputEvent::BatchExpand); // expand ObjectRef

        assert!(
            !app.async_ops.pending_expansions.is_empty(),
            "c on a collapsed ObjectRef var should trigger pending expansion"
        );
    }
}

mod object_expansion {
    //! Tests for async object expansion: pending/loading/expanded states, nested expansion,
    //! recursive collapse, static fields, and Esc cancellation on a loading node.
    use super::*;

    #[test]
    fn start_object_expansion_registers_pending_but_no_loading_before_threshold() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        // Enter StackFrames, expand frame 10, then move down to the ObjectRef var.
        app.handle_input(InputEvent::Enter); // → StackFrames, OnFrame(0)
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0} (ObjectRef 42)
        app.handle_input(InputEvent::Enter); // start_object_expansion(42), no loading yet.
        assert!(
            app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 42),
            "pending expansion must be registered"
        );
        let p = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p),
            ExpansionPhase::Collapsed,
            "loading must not be shown before threshold"
        );
    }

    #[test]
    fn poll_expansions_completes_and_moves_to_expanded() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0}
        app.handle_input(InputEvent::Enter); // start expansion; drain until worker finishes.
        drain(&mut app, &spawner);
        let p = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p),
            ExpansionPhase::Expanded
        );
    }

    #[test]
    fn enter_on_nested_object_field_starts_expansion() {
        // StubEngine.expand_object returns a field "child" ObjectRef(999)
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0}
        app.handle_input(InputEvent::Enter); // start expansion of object 42; drain until complete
        drain(&mut app, &spawner);
        // Object 42 expanded, has "child" field (ObjectRef 999) at index 1
        let p42 = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p42),
            ExpansionPhase::Expanded
        );
        // Navigate down to the "child" field (index 1 in flat list: field_path=[1])
        app.handle_input(InputEvent::Down); // → OnObjectField{0,0,[0]} (field "x")
        app.handle_input(InputEvent::Down); // → OnObjectField{0,0,[1]} (field "child" = ObjRef 999)
        app.handle_input(InputEvent::Enter); // start nested expansion of 999, no loading yet.
        assert!(
            app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 999),
            "pending expansion for 999 must be registered"
        );
        let p999 = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
            .field(FieldIdx(1))
            .build();
        assert_ne!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p999),
            ExpansionPhase::Loading,
            "loading must not be shown before threshold"
        );
    }

    #[test]
    fn collapse_object_recursive_called_on_enter_for_expanded_root_obj() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0}
        app.handle_input(InputEvent::Enter); // start expansion
        drain(&mut app, &spawner);
        // Now collapse via Enter on OnVar (expanded state)
        app.handle_input(InputEvent::Enter); // CollapseObj(42)
        let p = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p),
            ExpansionPhase::Collapsed
        );
    }

    #[test]
    fn enter_twice_on_nested_object_field_collapses_it() {
        // StubEngine.expand_object always returns [x:Int, child:ObjectRef(999)]
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0}
        app.handle_input(InputEvent::Enter); // start expansion of object 42
        drain(&mut app, &spawner);
        // Navigate to "child" field at path [1] (ObjectRef 999)
        app.handle_input(InputEvent::Down); // → OnObjectField{0,0,[0]} ("x")
        app.handle_input(InputEvent::Down); // → OnObjectField{0,0,[1]} ("child" = 999)
        app.handle_input(InputEvent::Enter); // start nested expansion of 999
        drain(&mut app, &spawner);
        let p999 = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
            .field(FieldIdx(1))
            .build();
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p999),
            ExpansionPhase::Expanded
        );
        // Enter again on the same field → CollapseNestedObj(999)
        app.handle_input(InputEvent::Enter);
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p999),
            ExpansionPhase::Collapsed
        );
    }

    #[test]
    fn enter_on_static_object_field_starts_and_collapses_expansion() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(
                42,
                Some(vec![FieldInfo {
                    name: "x".to_string(),
                    value: FieldValue::Int(1),
                }]),
            )
            .with_class_of(42, 500)
            .with_static_fields(
                500,
                vec![FieldInfo {
                    name: "S_CHILD".to_string(),
                    value: FieldValue::ObjectRef {
                        id: 777,
                        class_name: "Child".to_string(),
                        entry_count: None,
                        inline_value: None,
                    },
                }],
            )
            .with_expand(
                777,
                Some(vec![FieldInfo {
                    name: "leaf".to_string(),
                    value: FieldValue::Int(9),
                }]),
            );
        let (mut app, spawner) = app_with_manual_spawner(engine);

        app.handle_input(InputEvent::Enter); // -> StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // -> OnVar{0,0}
        app.handle_input(InputEvent::Enter); // expand object 42

        drain(&mut app, &spawner);

        // OnObjectField([0]) then toggle static section via Enter.
        app.handle_input(InputEvent::Down); // → field[0]
        app.handle_input(InputEvent::Down); // → SectionHeader
        app.handle_input(InputEvent::Enter); // toggle open
        app.handle_input(InputEvent::Down); // → StaticField[0]
        assert!(
            cursor_ends_with_static_field(app.stack_state.as_ref().unwrap().cursor()),
            "expected static field cursor, got {:?}",
            app.stack_state.as_ref().unwrap().cursor()
        );

        app.handle_input(InputEvent::Enter); // expand static object ref 777
        assert!(
            app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 777),
            "pending expansion for static object 777 must be registered"
        );

        drain(&mut app, &spawner);

        let p777 = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
            .static_field(StaticFieldIdx(0))
            .build();
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p777),
            ExpansionPhase::Expanded
        );

        app.handle_input(InputEvent::Enter); // collapse static object ref 777
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p777),
            ExpansionPhase::Collapsed
        );
    }

    #[test]
    fn escape_on_loading_node_cancels_expansion_without_leaving_stack_frames() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0}
        // Inject a still-pending expansion to avoid races with fast worker completion.
        let (_tx, rx) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let exp_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        app.async_ops.pending_expansions.insert(
            exp_path,
            PendingExpansion {
                rx,
                object_id: 42,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: false,
                handle: JobHandle::detached(),
            },
        );
        // Poll once — this triggers the Loading state deterministically.
        app.poll_expansions();
        let p = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p),
            ExpansionPhase::Loading
        );
        app.handle_input(InputEvent::Down); // → OnObjectLoadingNode{0,0}
        app.handle_input(InputEvent::Escape); // cancel expansion (not go-back)
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p),
            ExpansionPhase::Collapsed
        );
        // Focus must remain in StackFrames.
        assert_eq!(app.focus, Focus::StackFrames);
    }

    #[test]
    fn poll_expansions_after_collapse_does_not_reinsert_expanded() {
        // Scenario: user expands object, phase goes to
        // Loading, then user collapses via Left before the
        // background thread finishes. The real collapse arm
        // reverts the phase AND purges the pending entry by
        // path prefix (dropping its receiver), so a result
        // already queued in the channel is discarded with it.
        // poll_expansions must NOT re-insert Expanded.
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0}

        // Inject a pending expansion whose result will
        // arrive later.
        let (tx, rx) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let exp_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        app.async_ops.pending_expansions.insert(
            exp_path.clone(),
            PendingExpansion {
                rx,
                object_id: 42,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: false,
                handle: JobHandle::detached(),
            },
        );
        // Show Loading phase after threshold.
        app.poll_expansions();
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&exp_path),
            ExpansionPhase::Loading,
        );

        // Background thread delivers its result right as the
        // user collapses — the message is queued in the
        // channel before the receiver is torn down below.
        tx.send(Some(vec![])).unwrap();

        // Collapse via collapse_at_path (simulates Left key
        // on the var node while Loading). This mirrors the
        // real collapse arm: it reverts the phase AND purges
        // the pending entry by path prefix, mimicking
        // `pending_expansions.retain(|p, _| !p.starts_with(&path))`.
        // Dropping the entry drops its `rx`, so the already
        // queued message above is discarded with it.
        if let Some(s) = &mut app.stack_state {
            s.expansion.collapse_at_path(&exp_path);
        }
        app.async_ops
            .pending_expansions
            .retain(|p, _| !p.starts_with(&exp_path));
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&exp_path),
            ExpansionPhase::Collapsed,
            "phase must be Collapsed after manual collapse"
        );

        app.poll_expansions();

        // The expansion must NOT be re-inserted.
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&exp_path),
            ExpansionPhase::Collapsed,
            "poll_expansions must not re-insert Expanded \
             after collapse"
        );
        // No phantom node in flat items.
        let flat = app.stack_state.as_ref().unwrap().flat_items();
        assert!(
            !flat
                .iter()
                .any(|c| matches!(c, RenderCursor::LoadingNode(_))),
            "no LoadingNode after collapsed expansion: \
             {flat:?}"
        );
    }

    #[test]
    fn switching_thread_flushes_pending_expansions() {
        // Pending in-flight expansions from thread A must be
        // discarded when the user enters thread B, to prevent
        // results for thread A's objects from being applied
        // to thread B's StackState.
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine =
            StubEngine::with_threads_and_frames(&["main", "worker"], frames).with_vars(10, vars);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        // Enter thread 1 (main).
        app.handle_input(InputEvent::Enter);
        assert_eq!(app.focus, Focus::StackFrames);

        // Inject a pending expansion (loading_shown=false,
        // simulating a fast in-flight request).
        let (_tx, rx) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let exp_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        app.async_ops.pending_expansions.insert(
            exp_path,
            PendingExpansion {
                rx,
                object_id: 42,
                started: Instant::now(),
                loading_shown: false,
                handle: JobHandle::detached(),
            },
        );
        assert_eq!(app.async_ops.pending_expansions.len(), 1);

        // Esc back to ThreadList.
        app.handle_input(InputEvent::Escape);
        assert_eq!(app.focus, Focus::ThreadList);

        // Navigate to thread 2 (worker) and enter it.
        app.handle_input(InputEvent::Down);
        app.handle_input(InputEvent::Enter);
        assert_eq!(app.focus, Focus::StackFrames);

        // Pending expansions from thread 1 must be cleared.
        assert!(
            app.async_ops.pending_expansions.is_empty(),
            "switching threads must flush pending_expansions \
             from the previous thread"
        );
    }

    #[test]
    fn escape_before_threshold_cancels_expansion_effectively() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0}, cursor At(path)
        let oid = 42u64;
        let path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        app.start_object_expansion(oid, path.clone(), JobPriority::Interactive);
        assert!(app.async_ops.pending_expansions.contains_key(&path));

        // User escapes before the 200ms spinner threshold — the job is still
        // queued and the node is still RenderCursor::At (loading_shown == false).
        app.handle_input(InputEvent::Escape);

        // Now release the still-queued (or already-cancelled) job and poll.
        spawner.release_all();
        app.poll_expansions();

        assert!(
            !app.async_ops.pending_expansions.contains_key(&path),
            "the pending entry is gone after Escape"
        );
        let expanded = app
            .stack_state
            .as_ref()
            .map(|s| s.expansion_state_for_path(&path))
            .unwrap();
        assert_ne!(
            expanded,
            ExpansionPhase::Expanded,
            "a cancelled sub-threshold expansion must not graft"
        );
    }

    #[test]
    fn parent_collapse_discards_in_flight_child_expansion() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0}
        app.handle_input(InputEvent::Enter); // start expansion of parent object 42
        drain(&mut app, &spawner);

        // Navigate to the "child" field (ObjectRef 999) at [1] and start it —
        // do NOT drain, so the child expansion stays in flight.
        app.handle_input(InputEvent::Down); // → field[0] "x"
        app.handle_input(InputEvent::Down); // → field[1] "child" = 999
        let child_oid = 999u64;
        let child_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
            .field(FieldIdx(1))
            .build();
        app.start_object_expansion(child_oid, child_path.clone(), JobPriority::Interactive);
        assert!(app.async_ops.pending_expansions.contains_key(&child_path));

        // Cursor back on the parent, then recursively collapse it.
        app.handle_input(InputEvent::Up); // → field[0]
        app.handle_input(InputEvent::Up); // → parent var node (prefix of child_path)
        app.handle_input(InputEvent::Left); // recursive collapse of the parent

        assert!(
            !app.async_ops.pending_expansions.contains_key(&child_path),
            "collapsing an ancestor purges descendant in-flight expansions"
        );

        // A late result must not graft an orphaned Expanded phase.
        spawner.release_all();
        app.poll_expansions();
        let phase = app
            .stack_state
            .as_ref()
            .map(|s| s.expansion_state_for_path(&child_path))
            .unwrap();
        assert_ne!(
            phase,
            ExpansionPhase::Expanded,
            "no orphaned Expanded phase under a collapsed parent"
        );
    }

    #[test]
    fn interactive_expansion_jumps_ahead_of_a_running_batch() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42), make_obj_var(1, 777)];
        let parent_fields = vec![
            FieldInfo {
                name: "a".to_string(),
                value: FieldValue::ObjectRef {
                    id: 100,
                    class_name: "A".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "b".to_string(),
                value: FieldValue::ObjectRef {
                    id: 200,
                    class_name: "B".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            },
        ];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(42, Some(parent_fields));
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0} (ObjectRef 42)

        // Expand the parent so its two ObjectRef fields become visible,
        // collapsed descendants for BatchExpand to fan out over.
        app.handle_input(InputEvent::Enter); // start_object_expansion(42)
        drain(&mut app, &spawner);

        // Open a stack whose cursor sits above >= 2 collapsed expandable
        // objects, so BatchExpand (`c`) enqueues multiple Batch jobs.
        app.handle_input(InputEvent::BatchExpand);
        let batch_count = spawner.queued_len();
        assert!(batch_count >= 2, "batch enqueued multiple jobs");

        // A direct interactive expansion of a different object.
        let oid = 777u64;
        let path = NavigationPathBuilder::new(FrameId(10), VarIdx(1)).build();
        app.start_object_expansion(oid, path.clone(), JobPriority::Interactive);

        // The next released job must be the interactive one: after one
        // release, exactly that expansion resolves while the batch jobs
        // remain queued.
        spawner.release_next();
        app.poll_expansions();
        assert!(
            !app.async_ops.pending_expansions.contains_key(&path),
            "interactive expansion was served first"
        );
        assert_eq!(
            spawner.queued_len(),
            batch_count,
            "all batch jobs are still queued"
        );
    }
}

mod collection_paging {
    //! Tests for collection and array pagination: chunk layout, page loading, loading
    //! indicator, Esc, Left/Right in collection entries, ObjectRef expansion, nested
    //! collections.
    use super::*;

    fn make_var_collection_app(ec: u64) -> (App<StubEngine>, Arc<ManualSpawner>) {
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![VariableInfo {
            index: 0,
            value: FieldValue::ObjectRef {
                id: 888,
                class_name: "Object[]".to_string(),
                entry_count: Some(ec),
                inline_value: None,
            },
        }];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        app_with_manual_spawner(engine)
    }

    fn make_collection_app(ec: u64) -> (App<StubEngine>, Arc<ManualSpawner>) {
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![make_obj_var(0, 42)];
        let expand_fields = Some(vec![FieldInfo {
            name: "items".to_string(),
            value: FieldValue::ObjectRef {
                id: 888,
                class_name: "java.util.ArrayList".to_string(),
                entry_count: Some(ec),
                inline_value: None,
            },
        }]);
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(42, expand_fields);
        app_with_manual_spawner(engine)
    }

    fn nav_to_collection_field(app: &mut App<StubEngine>, spawner: &ManualSpawner) {
        app.handle_input(InputEvent::Enter); // StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → OnVar
        app.handle_input(InputEvent::Enter); // expand obj 42
        drain(app, spawner);
        app.handle_input(InputEvent::Down); // → items field
    }

    fn make_obj_entry_collection_app() -> (App<StubEngine>, Arc<ManualSpawner>) {
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![make_obj_var(0, 42)];
        let expand_fields = Some(vec![FieldInfo {
            name: "items".to_string(),
            value: FieldValue::ObjectRef {
                id: 889,
                class_name: "java.util.ArrayList".to_string(),
                entry_count: Some(3),
                inline_value: None,
            },
        }]);
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(42, expand_fields);
        app_with_manual_spawner(engine)
    }

    fn make_obj_entry_array_field_collection_app() -> (App<StubEngine>, Arc<ManualSpawner>) {
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![make_obj_var(0, 42)];
        let expand_fields = Some(vec![FieldInfo {
            name: "items".to_string(),
            value: FieldValue::ObjectRef {
                id: 889,
                class_name: "java.util.ArrayList".to_string(),
                entry_count: Some(3),
                inline_value: None,
            },
        }]);
        let entry_obj_fields = Some(vec![FieldInfo {
            name: "arr".to_string(),
            value: FieldValue::ObjectRef {
                id: 888,
                class_name: "Object[]".to_string(),
                entry_count: Some(250),
                inline_value: None,
            },
        }]);
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(42, expand_fields)
            .with_expand(700, entry_obj_fields);
        app_with_manual_spawner(engine)
    }

    fn make_collection_with_nested_collection_entries_app() -> (App<StubEngine>, Arc<ManualSpawner>)
    {
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![make_obj_var(0, 42)];
        let expand_fields = Some(vec![FieldInfo {
            name: "items".to_string(),
            value: FieldValue::ObjectRef {
                id: 890,
                class_name: "java.util.ArrayList".to_string(),
                entry_count: Some(1),
                inline_value: None,
            },
        }]);
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(42, expand_fields);
        app_with_manual_spawner(engine)
    }

    #[test]
    fn collection_enter_triggers_get_page_not_expand() {
        let (mut app, spawner) = make_collection_app(250);
        nav_to_collection_field(&mut app, &spawner);
        // Enter on collection field → StartCollection
        app.handle_input(InputEvent::Enter);
        // Should have pending_pages, not pending_expansions
        // for collection 888.
        assert!(
            !app.async_ops.pending_pages.is_empty(),
            "collection load should be pending"
        );
        assert!(
            !app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 888),
            "should NOT use expand_object for collection"
        );
    }

    #[test]
    fn collection_small_no_chunk_sections() {
        let (mut app, spawner) = make_collection_app(50);
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter);
        drain(&mut app, &spawner);
        let ss = app.stack_state.as_ref().unwrap();
        let cc = ss.expansion.collection_chunks.get(&888).unwrap();
        assert!(cc.eager_page.is_some());
        assert_eq!(cc.eager_page.as_ref().unwrap().entries.len(), 50);
        assert!(
            cc.chunk_pages.is_empty(),
            "<= 100 entries → no chunk sections"
        );
    }

    #[test]
    fn collection_250_chunk_layout() {
        let (mut app, spawner) = make_collection_app(250);
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter);
        drain(&mut app, &spawner);
        let ss = app.stack_state.as_ref().unwrap();
        let cc = ss.expansion.collection_chunks.get(&888).unwrap();
        // Eager page: 100 entries.
        assert_eq!(cc.eager_page.as_ref().unwrap().entries.len(), 100);
        // Chunk sections: [100..199], [200..249].
        let ranges = compute_chunk_ranges(250);
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0], (100, 100));
        assert_eq!(ranges[1], (200, 50));
        // All chunk sections start as Collapsed.
        for (offset, _) in &ranges {
            assert!(matches!(
                cc.chunk_pages.get(offset),
                Some(ChunkState::Collapsed)
            ));
        }
    }

    #[test]
    fn collection_3000_chunk_layout() {
        let ranges = compute_chunk_ranges(3000);
        // 9 sections of 100 + 2 sections of 1000
        assert_eq!(ranges.len(), 11);
        assert_eq!(ranges[0], (100, 100));
        assert_eq!(ranges[8], (900, 100));
        assert_eq!(ranges[9], (1000, 1000));
        assert_eq!(ranges[10], (2000, 1000));
    }

    #[test]
    fn collection_2348_last_chunk_truncated() {
        let ranges = compute_chunk_ranges(2348);
        let last = ranges.last().unwrap();
        assert_eq!(*last, (2000, 348));
    }

    #[test]
    fn chunk_section_enter_loads_correct_range() {
        let (mut app, spawner) = make_collection_app(250);
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter);
        drain(&mut app, &spawner);
        // Navigate down past eager entries to first chunk
        // section: 100 entries + 1 to pass them.
        for _ in 0..101 {
            app.handle_input(InputEvent::Down);
        }
        let ss = app.stack_state.as_ref().unwrap();
        // Should be on first chunk section [100..199].
        assert_eq!(
            cursor_chunk_section_offset(ss.cursor()),
            Some(100),
            "expected chunk section at offset 100, got {:?}",
            ss.cursor()
        );
        // Enter on chunk → LoadChunk(888, 100, 100).
        app.handle_input(InputEvent::Enter);
        assert!(
            app.async_ops.pending_pages.contains_key(&(888, 100)),
            "chunk load should be pending"
        );
        drain(&mut app, &spawner);
        let ss = app.stack_state.as_ref().unwrap();
        let cc = ss.expansion.collection_chunks.get(&888).unwrap();
        assert!(matches!(
            cc.chunk_pages.get(&100),
            Some(ChunkState::Loaded(_))
        ));
    }

    #[test]
    fn chunk_loading_indicator() {
        let (mut app, spawner) = make_collection_app(250);
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter);
        drain(&mut app, &spawner);
        // Navigate to first chunk.
        for _ in 0..101 {
            app.handle_input(InputEvent::Down);
        }
        app.handle_input(InputEvent::Enter);
        // Before threshold, chunk is not in Loading state (still Collapsed or absent).
        {
            let ss = app.stack_state.as_ref().unwrap();
            let cc = ss.expansion.collection_chunks.get(&888).unwrap();
            assert!(
                !matches!(cc.chunk_pages.get(&100), Some(ChunkState::Loading)),
                "chunk must NOT be Loading before threshold"
            );
        }
        // Simulate threshold elapsed.
        if let Some(pp) = app.async_ops.pending_pages.get_mut(&(888, 100)) {
            pp.started = Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10);
        }
        // Poll once — threshold triggers ChunkState::Loading.
        app.poll_pages();
        let ss = app.stack_state.as_ref().unwrap();
        let cc = ss.expansion.collection_chunks.get(&888).unwrap();
        assert!(
            matches!(cc.chunk_pages.get(&100), Some(ChunkState::Loading)),
            "chunk must be Loading after threshold"
        );
    }

    #[test]
    fn first_collection_page_shows_loading_indicator_after_threshold() {
        let (mut app, spawner) = make_collection_app(250);
        nav_to_collection_field(&mut app, &spawner);
        // Manually inject a PendingPage with an unsent channel so try_recv()
        // returns Empty (no real thread spawned that would return immediately).
        let (_tx, rx) = mpsc::channel::<Option<CollectionPage>>();
        app.async_ops.pending_pages.insert(
            (888, 0),
            PendingPage {
                rx,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: false,
                parent_path: None,
                handle: JobHandle::detached(),
                priority: JobPriority::Interactive,
            },
        );
        // Before polling: loading_shown must be false.
        assert!(
            !app.async_ops
                .pending_pages
                .get(&(888, 0))
                .unwrap()
                .loading_shown,
            "before poll, loading_shown must be false"
        );
        // One poll — threshold exceeded → loading_shown set.
        // Collections at offset 0 use ChunkState, not
        // ExpansionPhase, for the loading indicator.
        app.poll_pages();
        assert!(
            app.async_ops
                .pending_pages
                .get(&(888, 0))
                .unwrap()
                .loading_shown,
            "after threshold, loading_shown must be true"
        );
    }

    #[test]
    fn escape_from_collection_returns_to_thread_list() {
        let (mut app, spawner) = make_collection_app(250);
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter);
        drain(&mut app, &spawner);
        app.handle_input(InputEvent::Down);
        let ss = app.stack_state.as_ref().unwrap();
        assert!(
            cursor_ends_with_collection_entry(ss.cursor()),
            "expected collection entry cursor, got {:?}",
            ss.cursor()
        );
        app.handle_input(InputEvent::Escape);
        assert_eq!(
            app.focus,
            Focus::ThreadList,
            "Esc must return to ThreadList"
        );
    }

    #[test]
    fn escape_from_var_collection_returns_to_thread_list() {
        let (mut app, spawner) = make_var_collection_app(250);
        app.handle_input(InputEvent::Enter); // StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → OnVar{0,0}
        app.handle_input(InputEvent::Enter); // open coll
        drain(&mut app, &spawner);
        app.handle_input(InputEvent::Down); // → first entry

        app.handle_input(InputEvent::Escape);
        assert_eq!(app.focus, Focus::ThreadList);
    }

    #[test]
    fn start_collection_spawns_one_walker_and_stamps_parent_path() {
        let (mut app, _spawner) = make_var_collection_app(5);
        app.handle_input(InputEvent::Enter); // StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → OnVar{0,0}

        let cursor_path = match app.stack_state.as_ref().unwrap().cursor() {
            RenderCursor::At(p) => p.clone(),
            other => panic!("expected At cursor, got {other:?}"),
        };

        app.handle_input(InputEvent::Right); // Right on collection field → StartCollection command

        assert_eq!(
            app.engine.spawn_walker_calls().len(),
            1,
            "exactly one walker spawned"
        );
        let pending = app
            .async_ops
            .pending_pages
            .get(&(888, 0))
            .expect("page 0 pending");
        assert_eq!(pending.parent_path.as_ref(), Some(&cursor_path));
    }

    #[test]
    fn collapsing_a_collection_cancels_its_walker() {
        let (mut app, spawner) = make_var_collection_app(250);
        app.handle_input(InputEvent::Enter); // StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → OnVar{0,0}
        app.handle_input(InputEvent::Enter); // open coll, spawns walker(888)
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Left); // collapse → NodeCommand::CollapseCollection(888)

        assert_eq!(
            app.engine.cancel_walker_calls(),
            vec![888],
            "collapsing an open collection must cancel its walker exactly once"
        );
    }

    #[test]
    fn switching_threads_cancels_walkers_of_the_previous_stack() {
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![VariableInfo {
            index: 0,
            value: FieldValue::ObjectRef {
                id: 888,
                class_name: "Object[]".to_string(),
                entry_count: Some(250),
                inline_value: None,
            },
        }];
        let engine =
            StubEngine::with_threads_and_frames(&["main", "worker"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);

        app.handle_input(InputEvent::Enter); // enter thread 1 (main), StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → OnVar{0,0}
        app.handle_input(InputEvent::Enter); // open coll, spawns walker(888)
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Escape); // back to ThreadList
        app.handle_input(InputEvent::Down); // select thread 2 (worker)
        app.handle_input(InputEvent::Enter); // open thread 2's stack

        assert_eq!(
            app.engine.cancel_walker_calls(),
            vec![888],
            "opening a different thread's stack must cancel walkers of the outgoing stack"
        );
    }

    #[test]
    fn var_prim_array_triggers_collection_paging_not_expand() {
        // Regression: var with entry_count=Some(5) and class_name="int[]"
        // must dispatch StartCollection (pending_pages), not expand_object.
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![VariableInfo {
            index: 0,
            value: FieldValue::ObjectRef {
                id: 888,
                class_name: "int[]".to_string(),
                entry_count: Some(5),
                inline_value: None,
            },
        }];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → OnVar{0,0}
        app.handle_input(InputEvent::Enter); // must start collection paging, not expand_object
        assert!(
            app.async_ops.pending_pages.contains_key(&(888, 0)),
            "prim array var with entry_count must trigger collection paging"
        );
        assert!(
            !app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 888),
            "prim array var must not call expand_object"
        );
        drain(&mut app, &spawner);
        let ss = app.stack_state.as_ref().unwrap();
        assert!(
            ss.expansion.collection_chunks.contains_key(&888),
            "collection chunks must be present after polling"
        );
    }

    #[test]
    fn escape_from_chunk_section_returns_to_thread_list() {
        let (mut app, spawner) = make_collection_app(250);
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter);
        drain(&mut app, &spawner);
        for _ in 0..101 {
            app.handle_input(InputEvent::Down);
        }
        let ss = app.stack_state.as_ref().unwrap();
        assert!(
            cursor_is_chunk_section(ss.cursor()),
            "should be on chunk section, got {:?}",
            ss.cursor()
        );
        app.handle_input(InputEvent::Escape);
        assert_eq!(app.focus, Focus::ThreadList);
    }

    #[test]
    fn unsupported_type_falls_back_to_expand_object() {
        // Use collection ID 777 which StubEngine.get_page
        // returns None for.
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![make_obj_var(0, 42)];
        let expand_fields = Some(vec![FieldInfo {
            name: "tree".to_string(),
            value: FieldValue::ObjectRef {
                id: 777,
                class_name: "java.util.TreeMap".to_string(),
                entry_count: Some(50),
                inline_value: None,
            },
        }]);
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(42, expand_fields);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter);
        // poll_pages will get None and fall back to
        // expand_object.
        drain(&mut app, &spawner);
        let ss = app.stack_state.as_ref().unwrap();
        // Collection chunks should be gone.
        assert!(!ss.expansion.collection_chunks.contains_key(&777));
        // Should have fallen back to expand_object →
        // expansion state should be Expanded.
        let p777 = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
            .field(FieldIdx(0))
            .build();
        assert_eq!(ss.expansion_state_for_path(&p777), ExpansionPhase::Expanded,);
    }

    #[test]
    fn re_enter_on_loaded_chunk_toggles_collapse() {
        let (mut app, spawner) = make_collection_app(250);
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter);
        drain(&mut app, &spawner);
        // Navigate to first chunk, load it.
        for _ in 0..101 {
            app.handle_input(InputEvent::Down);
        }
        app.handle_input(InputEvent::Enter);
        drain(&mut app, &spawner);
        // Chunk is now Loaded.
        let ss = app.stack_state.as_ref().unwrap();
        assert!(matches!(
            ss.expansion
                .collection_chunks
                .get(&888)
                .unwrap()
                .chunk_pages
                .get(&100),
            Some(ChunkState::Loaded(_))
        ));
        // Enter again → ToggleChunk → Collapsed.
        app.handle_input(InputEvent::Enter);
        let ss = app.stack_state.as_ref().unwrap();
        assert!(matches!(
            ss.expansion
                .collection_chunks
                .get(&888)
                .unwrap()
                .chunk_pages
                .get(&100),
            Some(ChunkState::Collapsed)
        ));
    }

    #[test]
    fn entry_rendering_map_vs_list_format() {
        use crate::views::stack_view::StackState;
        // Verify format_entry_line for map entry.
        let map_entry = EntryInfo {
            index: 5,
            key: Some(FieldValue::Int(42)),
            value: FieldValue::Int(100),
        };
        let line = StackState::format_entry_line(&map_entry, "  ", None, false);
        assert!(line.contains("[5] 42 => 100"), "map entry format: {}", line);
        // List entry.
        let list_entry = EntryInfo {
            index: 3,
            key: None,
            value: FieldValue::Int(77),
        };
        let line = StackState::format_entry_line(&list_entry, "  ", None, false);
        assert!(line.contains("[3] 77"), "list entry format: {}", line);
        assert!(
            !line.contains("=>"),
            "list entry should not have =>: {}",
            line
        );
        // ObjectRef value shows "+" toggle when collapsed.
        let obj_entry = EntryInfo {
            index: 0,
            key: None,
            value: FieldValue::ObjectRef {
                id: 999,
                class_name: "java.lang.String".to_string(),
                entry_count: None,
                inline_value: None,
            },
        };
        let line_collapsed = StackState::format_entry_line(
            &obj_entry,
            "  ",
            Some(&crate::views::stack_view::ExpansionPhase::Collapsed),
            false,
        );
        assert!(
            line_collapsed.contains("+ [0]") && line_collapsed.contains("String"),
            "ObjectRef collapsed should show '+ [0] ...': {}",
            line_collapsed
        );
        let line_expanded = StackState::format_entry_line(
            &obj_entry,
            "  ",
            Some(&crate::views::stack_view::ExpansionPhase::Expanded),
            false,
        );
        assert!(
            line_expanded.contains("- [0]") && line_expanded.contains("String"),
            "ObjectRef expanded should show '- [0] ...': {}",
            line_expanded
        );
    }

    #[test]
    fn collection_entry_objectref_shows_plus_prefix() {
        let (mut app, spawner) = make_obj_entry_collection_app();
        // Navigate to collection field "items" (collection 889).
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let _ = frames; // already built in app
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter); // start collection load
        drain(&mut app, &spawner);
        // Navigate down to first entry (index 0).
        app.handle_input(InputEvent::Down);
        let ss = app.stack_state.as_ref().unwrap();
        assert!(
            matches!(cursor_collection_entry_ids(ss.cursor()), Some((_, 0))),
            "should be on entry 0, got {:?}",
            ss.cursor()
        );
        // The entry rendering is verified through format_entry_line above;
        // here we verify Enter triggers start_object_expansion.
        app.handle_input(InputEvent::Enter);
        // pending_expansions should contain ObjectRef id 700 (entry 0's value).
        assert!(
            app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 700),
            "entering on ObjectRef entry should start expansion of id 700"
        );
    }

    #[test]
    fn collection_entry_objectref_expanded_fields_appear_in_tree() {
        let (mut app, spawner) = make_obj_entry_collection_app();
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter);
        drain(&mut app, &spawner);
        // Navigate to entry 0 and expand it.
        app.handle_input(InputEvent::Down);
        app.handle_input(InputEvent::Enter); // start expand of id=700, then drain until done.
        drain(&mut app, &spawner);
        // Navigate down — should enter OnCollectionEntryObjField.
        app.handle_input(InputEvent::Down);
        let ss = app.stack_state.as_ref().unwrap();
        assert!(
            cursor_is_collection_entry_field(ss.cursor()),
            "after expanding entry 0, down should reach collection entry obj field, \
                 got {:?}",
            ss.cursor()
        );
    }

    #[test]
    fn collection_entry_object_field_collection_opens_without_failed_resolve() {
        let (mut app, spawner) = make_obj_entry_array_field_collection_app();
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter); // open collection 889
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Down); // -> OnCollectionEntry{collection_id:889, entry:0}
        app.handle_input(InputEvent::Enter); // expand entry object id=700
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Down); // -> OnCollectionEntryObjField (arr)
        {
            let ss = app.stack_state.as_ref().unwrap();
            assert!(
                cursor_is_collection_entry_field(ss.cursor()),
                "expected collection entry obj field before opening nested collection, got {:?}",
                ss.cursor()
            );
        }

        app.handle_input(InputEvent::Enter); // must StartCollection(888), not StartEntryObj(888)
        assert!(
            app.async_ops.pending_pages.contains_key(&(888, 0)),
            "nested collection field must trigger collection paging"
        );
        assert!(
            !app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 888),
            "nested collection field must not call expand_object on collection id"
        );

        drain(&mut app, &spawner);
        app.handle_input(InputEvent::Down); // -> first nested collection entry
        {
            let ss = app.stack_state.as_ref().unwrap();
            assert!(
                matches!(cursor_collection_entry_ids(ss.cursor()), Some((888, 0))),
                "expected first nested collection entry (cid=888, idx=0), got {:?}",
                ss.cursor()
            );
        }

        app.handle_input(InputEvent::Escape);
        assert_eq!(app.focus, Focus::ThreadList);
    }

    #[test]
    fn nested_collection_entry_object_array_opens_and_renders_children() {
        let (mut app, spawner) = make_collection_with_nested_collection_entries_app();
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter); // open collection 890
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Down); // -> entry 0 of collection 890 (value is Object[888])
        {
            let ss = app.stack_state.as_ref().unwrap();
            assert!(
                matches!(cursor_collection_entry_ids(ss.cursor()), Some((890, 0))),
                "expected entry 0 on outer collection (cid=890), got {:?}",
                ss.cursor()
            );
        }

        app.handle_input(InputEvent::Enter); // must StartCollection(888), not StartEntryObj(888)
        assert!(
            app.async_ops.pending_pages.contains_key(&(888, 0)),
            "nested collection entry must trigger collection paging"
        );
        assert!(
            !app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 888),
            "nested collection entry must not call expand_object on collection id"
        );

        drain(&mut app, &spawner);
        app.handle_input(InputEvent::Down); // -> first entry of nested collection 888
        {
            let ss = app.stack_state.as_ref().unwrap();
            assert!(
                matches!(cursor_collection_entry_ids(ss.cursor()), Some((888, 0))),
                "expected first nested collection entry (cid=888, idx=0), got {:?}",
                ss.cursor()
            );
        }

        app.handle_input(InputEvent::Escape);
        assert_eq!(app.focus, Focus::ThreadList);
    }

    #[test]
    fn right_on_nested_collection_entry_starts_collection_paging() {
        let (mut app, spawner) = make_collection_with_nested_collection_entries_app();
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter); // open collection 890
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Down); // -> entry 0 of collection 890 (value Object[] id=888)
        app.handle_input(InputEvent::Right); // must mirror Enter and StartCollection(888)

        assert!(
            app.async_ops.pending_pages.contains_key(&(888, 0)),
            "Right on nested collection entry must trigger collection paging"
        );
        assert!(
            !app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 888),
            "Right on nested collection entry must not call expand_object on collection id"
        );
    }

    #[test]
    fn right_on_collection_entry_object_field_collection_starts_collection_paging() {
        let (mut app, spawner) = make_obj_entry_array_field_collection_app();
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter); // open collection 889
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Down); // -> OnCollectionEntry{collection_id:889, entry:0}
        app.handle_input(InputEvent::Enter); // expand entry object id=700
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Down); // -> OnCollectionEntryObjField (arr)
        app.handle_input(InputEvent::Right); // must mirror Enter and StartCollection(888)

        assert!(
            app.async_ops.pending_pages.contains_key(&(888, 0)),
            "Right on collection-entry object field must trigger collection paging"
        );
        assert!(
            !app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 888),
            "Right on collection-entry object field must not call expand_object on collection id"
        );
    }

    #[test]
    fn left_on_primitive_collection_entry_navigates_to_parent_var() {
        let (mut app, spawner) = make_var_collection_app(250);
        app.handle_input(InputEvent::Enter); // StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // -> OnVar{0,0}
        app.handle_input(InputEvent::Enter); // open collection 888 from var
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Down); // -> first collection entry (primitive Int)
        {
            let ss = app.stack_state.as_ref().unwrap();
            assert!(
                cursor_ends_with_collection_entry(ss.cursor()),
                "expected collection entry before Left, got {:?}",
                ss.cursor()
            );
        }

        app.handle_input(InputEvent::Left);
        let ss = app.stack_state.as_ref().unwrap();
        assert_eq!(
            ss.cursor(),
            &RenderCursor::At(NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build()),
            "Left on primitive collection entry must navigate to parent var"
        );
    }

    #[test]
    fn left_on_primitive_collection_entry_object_field_navigates_to_parent_entry() {
        let (mut app, spawner) = make_obj_entry_collection_app();
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter); // open collection 889
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Down); // -> entry 0 (ObjectRef id=700)
        app.handle_input(InputEvent::Enter); // expand 700
        drain(&mut app, &spawner);

        app.handle_input(InputEvent::Down); // -> first entry object field (x:Int)
        {
            let ss = app.stack_state.as_ref().unwrap();
            assert!(
                cursor_is_collection_entry_field(ss.cursor()),
                "expected entry object field before Left, got {:?}",
                ss.cursor()
            );
        }

        app.handle_input(InputEvent::Left);
        let ss = app.stack_state.as_ref().unwrap();
        assert!(
            matches!(cursor_collection_entry_ids(ss.cursor()), Some((889, 0))),
            "Left on primitive entry object field must navigate to parent entry, got {:?}",
            ss.cursor()
        );
    }

    #[test]
    fn enter_on_empty_collection_var_is_noop() {
        let (mut app, _spawner) = make_var_collection_app(0);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → var row (Object[0])
        app.handle_input(InputEvent::Enter); // should be no-op

        assert!(
            app.async_ops.pending_expansions.is_empty(),
            "Enter on Object[0] must not start object expansion"
        );
        assert!(
            app.async_ops.pending_pages.is_empty(),
            "Enter on Object[0] must not start collection page load"
        );
    }

    #[test]
    fn right_on_empty_collection_var_is_noop() {
        let (mut app, _spawner) = make_var_collection_app(0);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → var row (Object[0])
        app.handle_input(InputEvent::Right); // should be no-op

        assert!(
            app.async_ops.pending_expansions.is_empty(),
            "Right on Object[0] must not start object expansion"
        );
        assert!(
            app.async_ops.pending_pages.is_empty(),
            "Right on Object[0] must not start collection page load"
        );
    }

    #[test]
    fn enter_on_empty_collection_field_is_noop() {
        let (mut app, spawner) = make_collection_app(0);
        nav_to_collection_field(&mut app, &spawner);
        app.handle_input(InputEvent::Enter); // should be no-op

        assert!(
            app.async_ops.pending_expansions.is_empty(),
            "Enter on field Object[0] must not start expansion"
        );
        assert!(
            app.async_ops.pending_pages.is_empty(),
            "Enter on field Object[0] must not start page load"
        );
    }

    fn make_static_empty_collection_app() -> (App<StubEngine>, Arc<ManualSpawner>) {
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(
                42,
                Some(vec![FieldInfo {
                    name: "x".to_string(),
                    value: FieldValue::Int(1),
                }]),
            )
            .with_class_of(42, 500)
            .with_static_fields(
                500,
                vec![FieldInfo {
                    name: "EMPTY".to_string(),
                    value: FieldValue::ObjectRef {
                        id: 777,
                        class_name: "ArrayList".to_string(),
                        entry_count: Some(0),
                        inline_value: None,
                    },
                }],
            );
        app_with_manual_spawner(engine)
    }

    fn nav_to_static_empty_collection(app: &mut App<StubEngine>, spawner: &ManualSpawner) {
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → OnVar
        app.handle_input(InputEvent::Enter); // expand object 42
        drain(app, spawner);
        app.handle_input(InputEvent::Down); // → x field
        app.handle_input(InputEvent::Down); // → SectionHeader
        app.handle_input(InputEvent::Enter); // toggle static section open
        app.handle_input(InputEvent::Down); // → EMPTY static field
    }

    #[test]
    fn enter_on_empty_collection_static_field_is_noop() {
        let (mut app, spawner) = make_static_empty_collection_app();
        nav_to_static_empty_collection(&mut app, &spawner);
        assert!(
            cursor_ends_with_static_field(app.stack_state.as_ref().unwrap().cursor()),
            "expected static field cursor, got {:?}",
            app.stack_state.as_ref().unwrap().cursor()
        );
        app.handle_input(InputEvent::Enter); // should be no-op

        assert!(
            app.async_ops.pending_expansions.is_empty(),
            "Enter on empty static collection must not start expansion"
        );
        assert!(
            app.async_ops.pending_pages.is_empty(),
            "Enter on empty static collection must not start page load"
        );
    }

    #[test]
    fn right_on_empty_collection_static_field_is_noop() {
        let (mut app, spawner) = make_static_empty_collection_app();
        nav_to_static_empty_collection(&mut app, &spawner);
        app.handle_input(InputEvent::Right); // should be no-op

        assert!(
            app.async_ops.pending_expansions.is_empty(),
            "Right on empty static collection must not start expansion"
        );
        assert!(
            app.async_ops.pending_pages.is_empty(),
            "Right on empty static collection must not start page load"
        );
    }

    fn make_empty_entry_collection_app() -> (App<StubEngine>, Arc<ManualSpawner>) {
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![make_obj_var(0, 42)];
        // Object 42 has field items: collection 891 (1 entry with entry_count == 0)
        let expand_fields = Some(vec![FieldInfo {
            name: "items".to_string(),
            value: FieldValue::ObjectRef {
                id: 891,
                class_name: "java.util.ArrayList".to_string(),
                entry_count: Some(1),
                inline_value: None,
            },
        }]);
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(42, expand_fields);
        app_with_manual_spawner(engine)
    }

    fn nav_to_empty_collection_entry(app: &mut App<StubEngine>, spawner: &ManualSpawner) {
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → OnVar
        app.handle_input(InputEvent::Enter); // expand object 42
        drain(app, spawner);
        app.handle_input(InputEvent::Down); // → items field
        app.handle_input(InputEvent::Enter); // open collection 891
        drain(app, spawner);
        app.handle_input(InputEvent::Down); // → entry [0] (empty ObjectRef)
    }

    #[test]
    fn enter_on_empty_collection_entry_is_noop() {
        let (mut app, spawner) = make_empty_entry_collection_app();
        nav_to_empty_collection_entry(&mut app, &spawner);
        app.handle_input(InputEvent::Enter); // should be no-op

        assert!(
            app.async_ops.pending_expansions.is_empty(),
            "Enter on empty collection entry must not start expansion"
        );
        assert!(
            app.async_ops.pending_pages.is_empty(),
            "Enter on empty collection entry must not start page load"
        );
    }

    #[test]
    fn right_on_empty_collection_entry_is_noop() {
        let (mut app, spawner) = make_empty_entry_collection_app();
        nav_to_empty_collection_entry(&mut app, &spawner);
        app.handle_input(InputEvent::Right); // should be no-op

        assert!(
            app.async_ops.pending_expansions.is_empty(),
            "Right on empty collection entry must not start expansion"
        );
        assert!(
            app.async_ops.pending_pages.is_empty(),
            "Right on empty collection entry must not start page load"
        );
    }

    #[test]
    fn poll_pages_fallback_grafts_to_collection_parent_path_not_moved_cursor() {
        // Arrange: a stack with two distinct navigable paths — collection_path
        // (where the failed page belongs) and cursor_path (where the user moved).
        let (mut app, spawner) = make_collection_app(3);
        nav_to_collection_field(&mut app, &spawner);
        let collection_path = match app.stack_state.as_ref().unwrap().cursor() {
            RenderCursor::At(p) => p.clone(),
            other => panic!("expected cursor on collection field, got {other:?}"),
        };
        let collection_cid = 888u64;

        // Move the cursor away from the collection node — simulates the user
        // navigating elsewhere while the collection page is still loading.
        app.handle_input(InputEvent::Up);
        let cursor_path = match app.stack_state.as_ref().unwrap().cursor() {
            RenderCursor::At(p) => p.clone(),
            other => panic!("expected cursor on var node, got {other:?}"),
        };
        assert_ne!(
            collection_path, cursor_path,
            "cursor must have moved to a distinct path"
        );

        // Inject a failed offset-0 page for the collection:
        let (tx, rx) = mpsc::channel::<Option<CollectionPage>>();
        tx.send(None).unwrap(); // Ok(None) → fallback path
        app.async_ops.pending_pages.insert(
            (collection_cid, 0),
            PendingPage {
                rx,
                started: Instant::now(),
                loading_shown: false,
                parent_path: Some(collection_path.clone()),
                handle: JobHandle::detached(),
                priority: JobPriority::Interactive,
            },
        );

        app.poll_pages();

        // Assert: fallback expansion keyed on the collection's own path,
        // never the moved cursor path.
        assert!(
            app.async_ops
                .pending_expansions
                .contains_key(&collection_path),
            "fallback must expand at the collection's parent_path"
        );
        assert!(
            !app.async_ops.pending_expansions.contains_key(&cursor_path),
            "fallback must NOT graft onto the moved cursor path"
        );
    }
}

mod camera {
    //! Tests for camera controls: Page Up/Down, scroll without moving cursor, centering,
    //! and no-ops in thread list or search mode.
    use super::*;

    #[test]
    fn page_up_down_scrolls_tree_by_visible_height() {
        // This is a general tree scroll test, not
        // collection-specific.
        use crate::views::stack_view::StackState;
        let frames: Vec<_> = (1..=30).map(make_frame).collect();
        let mut state = StackState::new(frames);
        state.set_visible_height(10);
        // Move to frame 5.
        for _ in 0..5 {
            state.move_down();
        }
        assert_eq!(
            *state.cursor(),
            RenderCursor::At(NavigationPathBuilder::frame_only(FrameId(6)))
        );
        state.move_page_down();
        assert_eq!(
            *state.cursor(),
            RenderCursor::At(NavigationPathBuilder::frame_only(FrameId(16)))
        );
        state.move_page_up();
        assert_eq!(
            *state.cursor(),
            RenderCursor::At(NavigationPathBuilder::frame_only(FrameId(6)))
        );
    }

    #[test]
    fn camera_scroll_in_stack_frames_shifts_offset_without_moving_cursor() {
        let frames: Vec<_> = (0..5).map(make_frame).collect();
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        app.handle_input(InputEvent::Enter); // -> StackFrames
        app.handle_input(InputEvent::Down); // -> frame 1
        app.handle_input(InputEvent::Down); // -> frame 2

        {
            let ss = app
                .stack_state
                .as_mut()
                .expect("stack_state must be present in stack focus");
            ss.set_visible_height(3);
            ss.set_list_state_offset_for_test(0);
        }

        app.handle_input(InputEvent::CameraScrollDown);

        let ss = app.stack_state.as_ref().unwrap();
        assert_eq!(ss.list_state_offset_for_test(), 1);
        assert_eq!(ss.selected_frame_id(), Some(2));
        assert_eq!(app.focus, Focus::StackFrames);
    }

    #[test]
    fn camera_scroll_in_thread_list_is_noop() {
        let engine = StubEngine::with_threads(&["main", "worker"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        let before = app.thread_list.selected_serial();

        app.handle_input(InputEvent::CameraScrollDown);
        app.handle_input(InputEvent::CameraScrollUp);

        assert_eq!(app.focus, Focus::ThreadList);
        assert_eq!(app.thread_list.selected_serial(), before);
        assert!(app.stack_state.is_none());
    }

    #[test]
    fn camera_scroll_in_search_mode_is_noop_and_keeps_filter() {
        let engine = StubEngine::with_threads(&["main", "worker"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        app.handle_input(InputEvent::SearchActivate);
        app.handle_input(InputEvent::SearchChar('w'));
        let before_selected = app.thread_list.selected_serial();

        app.handle_input(InputEvent::CameraScrollDown);

        assert_eq!(app.focus, Focus::ThreadList);
        assert!(app.thread_list.is_search_active());
        assert_eq!(app.thread_list.filter(), "w");
        assert_eq!(app.thread_list.selected_serial(), before_selected);
    }

    #[test]
    fn camera_center_in_stack_frames_centers_view_without_moving_cursor() {
        let frames: Vec<_> = (0..8).map(make_frame).collect();
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        app.handle_input(InputEvent::Enter); // -> StackFrames
        app.handle_input(InputEvent::Down); // -> frame 1
        app.handle_input(InputEvent::Down); // -> frame 2
        app.handle_input(InputEvent::Down); // -> frame 3

        {
            let ss = app
                .stack_state
                .as_mut()
                .expect("stack_state must be present in stack focus");
            ss.set_visible_height(5);
            ss.set_list_state_offset_for_test(0);
        }

        app.handle_input(InputEvent::CameraCenterSelection);

        let ss = app.stack_state.as_ref().unwrap();
        // selected(3), visible_height(5): center row index = 2 => offset = 1.
        assert_eq!(ss.list_state_offset_for_test(), 1);
        assert_eq!(ss.selected_frame_id(), Some(3));
        assert_eq!(app.focus, Focus::StackFrames);
    }

    #[test]
    fn camera_center_in_thread_list_is_noop() {
        let engine = StubEngine::with_threads(&["main", "worker"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        let before = app.thread_list.selected_serial();

        app.handle_input(InputEvent::CameraCenterSelection);

        assert_eq!(app.focus, Focus::ThreadList);
        assert_eq!(app.thread_list.selected_serial(), before);
        assert!(app.stack_state.is_none());
    }

    #[test]
    fn camera_page_scroll_in_stack_frames_shifts_offset_without_moving_cursor() {
        let frames: Vec<_> = (0..12).map(make_frame).collect();
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        app.handle_input(InputEvent::Enter); // -> StackFrames
        for _ in 0..7 {
            app.handle_input(InputEvent::Down);
        }

        {
            let ss = app
                .stack_state
                .as_mut()
                .expect("stack_state must be present in stack focus");
            ss.set_visible_height(4);
            ss.set_list_state_offset_for_test(0);
        }

        app.handle_input(InputEvent::CameraPageDown);

        let ss = app.stack_state.as_ref().unwrap();
        assert_eq!(ss.list_state_offset_for_test(), 4);
        assert_eq!(ss.selected_frame_id(), Some(7));
        assert_eq!(app.focus, Focus::StackFrames);
    }

    #[test]
    fn camera_page_scroll_in_thread_list_is_noop() {
        let engine = StubEngine::with_threads(&["main", "worker"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        let before = app.thread_list.selected_serial();

        app.handle_input(InputEvent::CameraPageDown);
        app.handle_input(InputEvent::CameraPageUp);

        assert_eq!(app.focus, Focus::ThreadList);
        assert_eq!(app.thread_list.selected_serial(), before);
        assert!(app.stack_state.is_none());
    }
}

mod loading_and_warnings {
    //! Tests for loading indicator threshold, warning emission on expansion failure or
    //! disconnected channel, and memory log formatting.
    use super::*;

    #[test]
    fn loading_indicator_not_shown_before_threshold() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter);
        app.handle_input(InputEvent::Enter);
        app.handle_input(InputEvent::Down);
        app.handle_input(InputEvent::Enter); // start_object_expansion(42) — completes fast.
        drain(&mut app, &spawner);
        // Expansion completed without ever setting Loading state.
        let p = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&p),
            ExpansionPhase::Expanded,
            "fast expansion must complete as Expanded \
             without ever showing Loading"
        );
    }

    #[test]
    fn failed_expansion_adds_warning_to_log() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 55)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(55, None); // force None → unresolvable
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter);
        app.handle_input(InputEvent::Enter);
        app.handle_input(InputEvent::Down);
        app.handle_input(InputEvent::Enter); // start expansion of 55, then drain for result.
        drain(&mut app, &spawner);
        assert_eq!(app.warnings.count(), 1);
        assert!(
            app.warnings.last().unwrap_or("").contains("0x37"),
            "warning must reference the object id; got: {:?}",
            app.warnings.last()
        );
    }

    #[test]
    fn disconnected_expansion_adds_warning_to_log() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 77)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        // Manually inject a disconnected pending expansion (tx dropped immediately).
        let (tx, rx) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        drop(tx); // disconnect
        let exp_path = NavigationPathBuilder::new(FrameId(100), VarIdx(0)).build();
        app.async_ops.pending_expansions.insert(
            exp_path,
            PendingExpansion {
                rx,
                object_id: 77,
                started: Instant::now(),
                loading_shown: false,
                handle: JobHandle::detached(),
            },
        );
        app.poll_expansions();
        assert_eq!(app.warnings.count(), 1);
        assert!(
            app.warnings.last().unwrap_or("").contains("0x4D"),
            "warning must reference the object id 0x4D (77); got: {:?}",
            app.warnings.last()
        );
    }

    #[test]
    fn format_memory_log_produces_correct_output() {
        let s = format_memory_log(42 * 1024 * 1024, 512 * 1_048_576, 38 * 1024 * 1024);
        assert_eq!(
            s,
            "[memory] cache 42 MB / 512 MB budget | skeleton 38 MB (non-evictable)"
        );
    }

    #[test]
    fn format_memory_log_rounds_down_to_mb() {
        // 1.9 MB → 1 MB (integer division rounds down)
        let s = format_memory_log(1024 * 1024 + 900_000, 1_048_576, 0);
        assert!(s.contains("cache 1 MB"), "expected round-down; got: {s}");
        assert!(s.contains("skeleton 0 MB"), "got: {s}");
    }

    #[test]
    fn loading_indicator_shown_if_not_yet_complete_after_threshold() {
        // Use a slow channel: create the receiver manually without sending a result.
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 99)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter);
        app.handle_input(InputEvent::Enter);
        app.handle_input(InputEvent::Down);
        // Manually insert a PendingExpansion with an unsent channel and past started time.
        let (_tx, rx) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let exp_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        app.async_ops.pending_expansions.insert(
            exp_path.clone(),
            PendingExpansion {
                rx,
                object_id: 99,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: false,
                handle: JobHandle::detached(),
            },
        );
        // Poll once — threshold exceeded, loading_shown transitions to true.
        app.poll_expansions();
        // Verify loading_shown was set.
        let pe = app.async_ops.pending_expansions.get(&exp_path).unwrap();
        assert!(
            pe.loading_shown,
            "loading_shown must be set after threshold"
        );
    }
}

mod status_line_priority {
    //! Tests for `resolve_status_line` (TUI-13): a fresh transient status
    //! outranks a session warning for `STATUS_TTL`, then falls back to it.
    use super::*;

    #[test]
    fn transient_status_wins_over_session_warning_within_ttl() {
        let out = resolve_status_line(
            Some(("Terminal too narrow", Duration::from_millis(500))),
            Some("135000 objects skipped"),
            Duration::from_secs(3),
        );
        assert_eq!(out.as_deref(), Some("Terminal too narrow"));
    }

    #[test]
    fn session_warning_shows_after_transient_ttl_expires() {
        let out = resolve_status_line(
            Some(("Terminal too narrow", Duration::from_secs(5))),
            Some("135000 objects skipped"),
            Duration::from_secs(3),
        );
        assert_eq!(out.as_deref(), Some("135000 objects skipped"));
    }

    #[test]
    fn transient_expires_after_ttl_when_no_session_warning() {
        let out = resolve_status_line(
            Some(("Pin context changed", Duration::from_secs(5))),
            None,
            Duration::from_secs(3),
        );
        assert_eq!(out.as_deref(), None);
    }

    #[test]
    fn fresh_transient_shows_when_no_session_warning() {
        let out = resolve_status_line(
            Some(("Pin context changed", Duration::from_millis(500))),
            None,
            Duration::from_secs(3),
        );
        assert_eq!(out.as_deref(), Some("Pin context changed"));
    }

    #[test]
    fn nothing_shows_when_both_absent() {
        assert_eq!(
            resolve_status_line(None, None, Duration::from_secs(3)),
            None
        );
    }
}

mod favorites {
    //! Tests for the favorites panel: toggle visibility/focus, help overlay, navigate-to-source
    //! (exact thread, field, collection entry, stale path, nested entries, duplicate name
    //! resolution), and snapshot page-limit enforcement.
    use super::*;

    #[test]
    fn hidden_favorites_panel_forces_focus_back_to_previous_panel() {
        use crate::favorites::{PinnedItem, PinnedSnapshot};
        use ratatui::{Terminal, backend::TestBackend};

        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.pinned.push(PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Primitive {
                value_label: "42".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: make_pin_key_var(1, "main", 1, 0),
        });
        app.sync_favorites_selection();
        app.prev_focus = Focus::StackFrames;
        app.focus = Focus::Favorites;

        let backend = TestBackend::new(100, 20); // < MIN_WIDTH_FAVORITES_PANEL
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();

        assert_eq!(app.last_area_width, 100);
        assert_eq!(
            app.focus,
            Focus::StackFrames,
            "focus must return to previous panel when favorites is hidden"
        );
    }

    #[test]
    fn toggle_help_sets_show_help_true() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        assert!(!app.show_help);
        let action = app.handle_input(InputEvent::ToggleHelp);
        assert_eq!(action, AppAction::Continue);
        assert!(app.show_help);
    }

    #[test]
    fn toggle_help_twice_sets_show_help_false() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::ToggleHelp);
        app.handle_input(InputEvent::ToggleHelp);
        assert!(!app.show_help);
    }

    #[test]
    fn up_still_routes_when_show_help_is_true() {
        let engine = StubEngine::with_threads(&["main", "worker"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Down); // selection moves to worker
        app.show_help = true;
        app.handle_input(InputEvent::Up); // selection moves back to main
        assert_eq!(app.thread_list.selected_serial(), Some(1));
    }

    #[test]
    fn quit_returns_app_action_quit_when_show_help_is_true() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.show_help = true;
        assert_eq!(app.handle_input(InputEvent::Quit), AppAction::Quit);
    }

    #[test]
    fn tab_from_favorites_cycles_to_thread_list() {
        use crate::favorites::{PinnedItem, PinnedSnapshot};

        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.pinned.push(PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Primitive {
                value_label: "42".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: make_pin_key_var(1, "main", 1, 0),
        });
        app.last_area_width = MIN_WIDTH_FAVORITES_PANEL;
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::Tab);
        assert_eq!(app.focus, Focus::ThreadList);
    }

    #[test]
    fn favorites_navigate_to_source_empty_list_no_panic() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.focus = Focus::Favorites;

        let action = app.handle_input(InputEvent::NavigateToSource);

        assert_eq!(action, AppAction::Continue);
        assert_eq!(app.focus, Focus::Favorites);
        assert!(app.stack_state.is_none());
    }

    #[test]
    fn favorites_navigate_to_source_zero_match_emits_warning() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        // thread_id=2 — does not exist in this engine (only thread serial=1)
        app.pinned
            .push(make_favorite_item_with_tid(2, "worker", 10));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);

        assert_eq!(
            app.ui_status.as_deref(),
            Some("Thread 'worker' no longer found")
        );
        assert_eq!(app.focus, Focus::Favorites);
        assert!(app.stack_state.is_none());
    }

    #[test]
    fn favorites_navigate_to_source_selects_correct_thread() {
        let engine = StubEngine::with_thread_specific_frames(
            &["main", "worker"],
            &[(1, vec![make_frame(11)]), (2, vec![make_frame(22)])],
        );
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        // "worker" is thread serial=2 in this engine
        app.pinned
            .push(make_favorite_item_with_tid(2, "worker", 22));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);

        assert_eq!(app.focus, Focus::StackFrames);
        assert!(app.ui_status.is_none());
        assert_eq!(
            app.stack_state.as_ref().unwrap().selected_frame_id(),
            Some(22)
        );
        assert_eq!(app.thread_list.selected_serial(), Some(2));
    }

    #[test]
    fn favorites_navigate_to_source_positions_on_field_when_possible() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        drain(&mut app, &spawner);

        assert_eq!(app.focus, Focus::StackFrames);
        assert_eq!(
            app.stack_state.as_ref().unwrap().cursor(),
            &RenderCursor::At(
                NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                    .field(FieldIdx(1))
                    .build()
            )
        );
    }

    #[test]
    fn favorites_navigate_to_source_positions_on_collection_entry() {
        use crate::favorites::{PinnedItem, PinnedSnapshot};

        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(
                42,
                Some(vec![FieldInfo {
                    name: "items".to_string(),
                    value: FieldValue::ObjectRef {
                        id: 889,
                        class_name: "Object[]".to_string(),
                        entry_count: Some(3),
                        inline_value: None,
                    },
                }]),
            );
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.pinned.push(PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "var[0][1]".to_string(),
            snapshot: PinnedSnapshot::Primitive {
                value_label: "dummy".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: make_pin_key_coll_entry(1, "main", 10, 0, &[0], 889, 1),
        });
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        drain(&mut app, &spawner);

        assert_eq!(app.focus, Focus::StackFrames);
        assert_eq!(
            app.stack_state.as_ref().unwrap().cursor(),
            &RenderCursor::At(
                NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                    .field(FieldIdx(0))
                    .collection_entry(CollectionId(889), EntryIdx(1))
                    .build()
            )
        );
    }

    #[test]
    fn favorites_navigate_to_source_positions_on_collection_entry_obj_field() {
        use crate::favorites::{PinnedItem, PinnedSnapshot};

        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(
                42,
                Some(vec![FieldInfo {
                    name: "items".to_string(),
                    value: FieldValue::ObjectRef {
                        id: 889,
                        class_name: "Object[]".to_string(),
                        entry_count: Some(3),
                        inline_value: None,
                    },
                }]),
            );
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.pinned.push(PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "var[0][1].child".to_string(),
            snapshot: PinnedSnapshot::Primitive {
                value_label: "dummy".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: make_pin_key_coll_entry_field(1, "main", 10, 0, &[0], 889, 1, &[1]),
        });
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        drain(&mut app, &spawner);

        assert_eq!(app.focus, Focus::StackFrames);
        assert_eq!(
            app.stack_state.as_ref().unwrap().cursor(),
            &RenderCursor::At(
                NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                    .field(FieldIdx(0))
                    .collection_entry(CollectionId(889), EntryIdx(1))
                    .field(FieldIdx(1))
                    .build()
            )
        );
    }

    #[test]
    fn favorites_navigate_to_source_collection_entry_with_stale_path_uses_semantic_match() {
        use crate::favorites::{PinnedItem, PinnedSnapshot};

        let frames = vec![make_frame(10)];
        let vars = vec![VariableInfo {
            index: 0,
            value: FieldValue::ObjectRef {
                id: 889,
                class_name: "Object[]".to_string(),
                entry_count: Some(3),
                inline_value: None,
            },
        }];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.pinned.push(PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "var[0][1]".to_string(),
            snapshot: PinnedSnapshot::Primitive {
                value_label: "dummy".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            // Var at index 0 is directly the collection (no field hops).
            key: make_pin_key_coll_entry(1, "main", 10, 0, &[], 889, 1),
        });
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        drain(&mut app, &spawner);

        assert_eq!(app.focus, Focus::StackFrames);
        assert_eq!(
            app.stack_state.as_ref().unwrap().cursor(),
            &RenderCursor::At(
                NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                    .collection_entry(CollectionId(889), EntryIdx(1))
                    .build()
            )
        );
    }

    #[test]
    fn favorites_navigate_to_source_nested_collection_entry_uses_restore_cursor_chain() {
        use crate::favorites::{PinnedItem, PinnedSnapshot};

        let frames = vec![make_frame(10)];
        let vars = vec![VariableInfo {
            index: 0,
            value: FieldValue::ObjectRef {
                id: 889,
                class_name: "Object[]".to_string(),
                entry_count: Some(3),
                inline_value: None,
            },
        }];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(
                701,
                Some(vec![FieldInfo {
                    name: "inner".to_string(),
                    value: FieldValue::ObjectRef {
                        id: 890,
                        class_name: "Object[]".to_string(),
                        entry_count: Some(1),
                        inline_value: None,
                    },
                }]),
            );
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.pinned.push(PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "var[0][1].inner[0]".to_string(),
            snapshot: PinnedSnapshot::Primitive {
                value_label: "dummy".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            // var[0][1].inner (field 0 of entry 1's object) is collection 890, entry 0.
            key: crate::favorites::PinKey {
                thread_id: ThreadId(1),
                thread_name: "main".to_string(),
                nav_path: NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                    .collection_entry(CollectionId(889), EntryIdx(1))
                    .field(FieldIdx(0))
                    .collection_entry(CollectionId(890), EntryIdx(0))
                    .build(),
            },
        });
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        drain(&mut app, &spawner);

        assert_eq!(app.focus, Focus::StackFrames);
        assert_eq!(
            app.stack_state.as_ref().unwrap().cursor(),
            &RenderCursor::At(
                NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                    .collection_entry(CollectionId(889), EntryIdx(1))
                    .field(FieldIdx(0))
                    .collection_entry(CollectionId(890), EntryIdx(0))
                    .build()
            )
        );
    }

    #[test]
    fn favorites_navigate_to_source_navigates_by_thread_id_when_names_duplicate() {
        // Two threads with the same name "dup"; navigation uses thread_id (serial),
        // not thread_name, so there is no ambiguity.
        let engine = StubEngine::with_thread_specific_frames(
            &["dup", "dup"],
            &[(1, vec![make_frame(11)]), (2, vec![make_frame(22)])],
        );
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        // thread_id=1 → "dup" serial=1, frame_id=11
        app.pinned.push(make_favorite_item("dup", 11));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);

        assert_eq!(app.focus, Focus::StackFrames);
        assert!(
            app.ui_status.is_none(),
            "no warning expected for thread_id-based navigation"
        );
        assert_eq!(
            app.stack_state.as_ref().unwrap().selected_frame_id(),
            Some(11),
            "should navigate to frame_id=11 (thread serial=1)"
        );
    }

    #[test]
    fn favorites_navigate_to_source_frame_positioning_found() {
        let engine = StubEngine::with_thread_specific_frames(
            &["main"],
            &[(1, vec![make_frame(10), make_frame(20)])],
        );
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.pinned.push(make_favorite_item("main", 20));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);

        assert_eq!(app.focus, Focus::StackFrames);
        assert_eq!(
            app.stack_state.as_ref().unwrap().selected_frame_id(),
            Some(20)
        );
    }

    #[test]
    fn favorites_f_last_item_empty_panel_focus() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter);
        assert_eq!(app.focus, Focus::StackFrames);
        app.pinned.push(make_favorite_item("main", 10));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::ToggleFavorite);
        assert_eq!(app.focus, Focus::StackFrames);

        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.pinned.push(make_favorite_item("main", 10));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::ToggleFavorite);
        assert_eq!(app.focus, Focus::ThreadList);
    }

    #[test]
    fn c_key_expands_collapsed_pinned_subtree() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        let mut object_fields = HashMap::new();
        object_fields.insert(
            1u64,
            vec![FieldInfo {
                name: "x".to_string(),
                value: FieldValue::Int(1),
            }],
        );
        let root_path = NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build();
        let mut local_collapsed = HashSet::new();
        local_collapsed.insert(root_path.clone());
        app.pinned.push(PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Subtree {
                root_id: 1,
                object_fields,
                object_static_fields: HashMap::new(),
                collection_chunks: HashMap::new(),
                truncated: false,
            },
            local_collapsed,
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: make_pin_key_var(1, "main", 1, 0),
        });
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        assert!(!app.pinned[0].local_collapsed.is_empty());

        // 'c' should clear local_collapsed (expand all)
        app.handle_input(InputEvent::BatchExpand);

        assert!(
            app.pinned[0].local_collapsed.is_empty(),
            "local_collapsed must be empty after 'c' expand"
        );
        assert_eq!(
            app.favorites_list_state.abs_row(),
            0,
            "c must not move cursor away from current position"
        );
    }

    /// TUI-11: pin metadata (`row_counts`) must refresh on MUTATION, not on
    /// render. Collapsing a pinned subtree row via `Left` shortens the item;
    /// `row_counts` must reflect that immediately, WITHOUT a render pass. RED
    /// before the mutation handlers were wired to `recompute_pin_metadata`
    /// (render was the only refresh point); GREEN after.
    #[test]
    fn pin_metadata_is_fresh_after_local_collapse_without_render() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        let mut object_fields = HashMap::new();
        object_fields.insert(
            1u64,
            vec![FieldInfo {
                name: "child".to_string(),
                value: FieldValue::ObjectRef {
                    id: 2,
                    class_name: "Node".to_string(),
                    entry_count: None,
                    inline_value: None,
                },
            }],
        );
        object_fields.insert(
            2u64,
            vec![FieldInfo {
                name: "x".to_string(),
                value: FieldValue::Int(1),
            }],
        );
        app.pinned.push(PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Foo.bar()".to_string(),
            item_label: "var[0]".to_string(),
            snapshot: PinnedSnapshot::Subtree {
                root_id: 1,
                object_fields,
                object_static_fields: HashMap::new(),
                collection_chunks: HashMap::new(),
                truncated: false,
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: make_pin_key_var(1, "main", 1, 0),
        });
        app.sync_favorites_selection();
        app.recompute_pin_metadata(); // baseline (expanded)
        app.focus = Focus::Favorites;

        let before = app.favorites_list_state.row_counts_for_test()[0];

        // Move onto the toggleable child-field row, then collapse it (Left).
        app.handle_input(InputEvent::Down);
        app.handle_input(InputEvent::Left);

        // No render pass — row_counts must already reflect the collapse.
        let after = app.favorites_list_state.row_counts_for_test()[0];
        assert!(
            after < before,
            "row_counts must refresh on mutation without render \
             (before={before}, after={after})"
        );
    }

    #[test]
    fn bn_keys_noop_when_no_pinned_items() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::PrevPin);
        assert!(app.pinned.is_empty());
        assert_eq!(app.favorites_list_state.selected_index(), 0);

        app.handle_input(InputEvent::NextPin);
        assert!(app.pinned.is_empty());
        assert_eq!(app.favorites_list_state.selected_index(), 0);
    }

    // 6.16
    #[test]
    fn handle_favorites_input_h_noop_when_no_pinned_items() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.focus = Focus::Favorites;

        // No panic expected; pinned remains empty.
        app.handle_input(InputEvent::HideField);
        assert!(app.pinned.is_empty());
    }
}

mod focus {
    //! Tests for focus management: Tab cycling between panels, key routing in search mode,
    //! Quit from various contexts, and object-ID toggle.
    use super::*;

    /// Feeds a raw character through the real translation layer, exactly as
    /// `run_loop` does: the mode is read from the app state *before* the event
    /// is handled.
    fn type_char(app: &mut App<StubEngine>, c: char, mods: KeyModifiers) {
        let key = KeyEvent {
            code: KeyCode::Char(c),
            modifiers: mods,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        let ev = crate::input::from_key(key, &app.keymap, app.input_mode())
            .expect("printable key must translate to an event");
        app.handle_input(ev);
    }

    #[test]
    fn typing_f_during_search_filters_instead_of_toggling_favorite() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::SearchActivate);

        type_char(&mut app, 'f', KeyModifiers::NONE);

        assert_eq!(app.thread_list.filter(), "f");
    }

    #[test]
    fn typing_q_during_search_filters_instead_of_quitting() {
        let engine = StubEngine::with_threads(&["request-queue"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::SearchActivate);

        type_char(&mut app, 'q', KeyModifiers::NONE);

        assert_eq!(app.thread_list.filter(), "q");
        assert!(app.thread_list.is_search_active());
    }

    /// TUI-01 acceptance: `m`, `a`, `i`, `n` — where `i` is bound to
    /// `ToggleObjectIds` and `n` to `NextPin`. Before this lot the filter
    /// received only "ma".
    #[test]
    fn typing_main_during_search_selects_the_main_thread() {
        let engine = StubEngine::with_threads(&["http-nio-8080", "main", "request-queue"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::SearchActivate);

        for c in "main".chars() {
            type_char(&mut app, c, KeyModifiers::NONE);
        }

        assert_eq!(app.thread_list.filter(), "main");
        assert_eq!(app.thread_list.filtered_count(), 1);
        assert!(
            app.thread_list.selected_serial().is_some(),
            "the only surviving thread must be selected"
        );
    }

    /// The slash in a thread name must be typable (R1b).
    #[test]
    fn typing_a_slash_during_search_filters_instead_of_reactivating_search() {
        let engine = StubEngine::with_threads(&["OkHttp https://api", "main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::SearchActivate);

        for c in "https://".chars() {
            type_char(&mut app, c, KeyModifiers::NONE);
        }

        assert_eq!(app.thread_list.filter(), "https://");
        assert_eq!(app.thread_list.filtered_count(), 1);
    }

    #[test]
    fn handle_input_quit_returns_app_action_quit() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        assert_eq!(app.handle_input(InputEvent::Quit), AppAction::Quit);
    }

    #[test]
    fn tab_from_thread_list_with_no_stack_state_is_noop() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        assert_eq!(app.focus, Focus::ThreadList);
        app.handle_input(InputEvent::Tab);
        assert_eq!(app.focus, Focus::ThreadList);
    }

    #[test]
    fn tab_from_thread_list_with_stack_state_moves_to_stack_frames() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → StackFrames, stack_state = Some(...)
        app.focus = Focus::ThreadList; // simulate returning to thread list
        app.handle_input(InputEvent::Tab);
        assert_eq!(app.focus, Focus::StackFrames);
    }

    #[test]
    fn tab_from_stack_frames_returns_to_thread_list() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → StackFrames
        assert_eq!(app.focus, Focus::StackFrames);
        app.handle_input(InputEvent::Tab);
        assert_eq!(app.focus, Focus::ThreadList);
    }

    #[test]
    fn search_activate_in_non_search_mode_activates_search() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        assert!(!app.thread_list.is_search_active());
        app.handle_input(InputEvent::SearchActivate);
        assert!(app.thread_list.is_search_active());
    }

    /// TUI-22: with search active, the only key that can still produce
    /// `InputEvent::Quit` is Ctrl+C. `q` types a literal `q` (see
    /// `typing_q_during_search_filters_instead_of_quitting`). This test asserts
    /// the escape hatch still fires at the `App` layer.
    #[test]
    fn ctrl_c_quit_event_with_search_active_returns_quit() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::SearchActivate);
        assert!(app.thread_list.is_search_active());
        assert_eq!(app.handle_input(InputEvent::Quit), AppAction::Quit);
    }

    #[test]
    fn quit_from_stack_frames_returns_quit() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → StackFrames
        assert_eq!(app.handle_input(InputEvent::Quit), AppAction::Quit);
    }

    #[test]
    fn tab_from_thread_list_with_search_active_moves_to_stack_frames() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.focus = Focus::ThreadList;
        app.handle_input(InputEvent::SearchActivate);
        assert!(app.thread_list.is_search_active());

        app.handle_input(InputEvent::Tab);
        assert_eq!(app.focus, Focus::StackFrames);
    }

    #[test]
    fn toggle_object_ids_noop_outside_stack_frames_focus() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        assert!(!app.show_object_ids);

        app.handle_input(InputEvent::ToggleObjectIds);

        assert!(!app.show_object_ids);
    }

    #[test]
    fn toggle_object_ids_in_stack_frames_focus_toggles_flag() {
        let frames = vec![make_frame(10)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.handle_input(InputEvent::Enter);
        assert_eq!(app.focus, Focus::StackFrames);
        assert!(!app.show_object_ids);

        app.handle_input(InputEvent::ToggleObjectIds);
        assert!(app.show_object_ids);

        app.handle_input(InputEvent::ToggleObjectIds);
        assert!(!app.show_object_ids);
    }
}

mod async_navigation {
    //! Task 5 tests (5.1–5.12) for story 9-11: async go-to-pin and scroll-to-target.
    use super::*;

    // -------------------------------------------------------------------------
    // 5.1 — navigate_to_path defers (non-blocking) when expansion is required.
    // -------------------------------------------------------------------------
    #[test]
    fn navigate_to_path_defers_on_unexpanded_object() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        // NavigateToSource should defer immediately (object 42 not yet expanded).
        app.handle_input(InputEvent::NavigateToSource);

        // Walk deferred — pending_navigation is set and spinner is active.
        assert!(
            app.pending_navigation.is_some(),
            "pending_navigation must be set on deferral"
        );
        // The spinner is derived once per tick, as `run_loop` step 4 does.
        app.update_spinner_state();
        assert_eq!(
            app.spinner.state(),
            SpinnerState::NavigatingToPin,
            "spinner must show NavigatingToPin during async wait"
        );
        let awaited = &app.pending_navigation.as_ref().unwrap().awaited;
        assert_eq!(
            *awaited,
            AwaitedResource::ObjectExpansion(42),
            "must await expansion of object 42"
        );
    }

    // -------------------------------------------------------------------------
    // 5.2 — after full walk, cursor_index matches the target in flat_items.
    // -------------------------------------------------------------------------
    #[test]
    fn cursor_index_matches_target_after_full_walk() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        drain(&mut app, &spawner);

        let ss = app.stack_state.as_ref().unwrap();
        let target = RenderCursor::At(
            NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                .field(FieldIdx(1))
                .build(),
        );
        let flat = ss.flat_items();
        let idx = flat.iter().position(|c| c == &target);
        assert!(
            idx.is_some(),
            "target cursor must appear in flat_items after walk"
        );
        let cursor_idx = flat.iter().position(|c| c == ss.cursor());
        assert_eq!(cursor_idx, idx, "cursor_index must match target position");
    }

    // -------------------------------------------------------------------------
    // 5.3 — App-level scroll: cursor placed in upper third after navigation.
    // -------------------------------------------------------------------------
    #[test]
    fn scroll_positions_cursor_in_upper_third_after_navigation() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        // Open the stack first from ThreadList focus so stack_state is Some.
        app.handle_input(InputEvent::Enter); // ThreadList → opens stack
        // Set visible height before navigation (persists since stack won't be recreated).
        if let Some(s) = &mut app.stack_state {
            s.set_visible_height(3);
        }

        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        drain(&mut app, &spawner);

        // After navigation, scroll offset must be consistent with upper-third rule.
        // With visible_height=3, upper_third=1. Offset = target_idx - 1 (clamped).
        if let Some(s) = app.stack_state.as_ref() {
            let flat = s.flat_items();
            let target = RenderCursor::At(
                NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                    .field(FieldIdx(1))
                    .build(),
            );
            if let Some(target_idx) = flat.iter().position(|c| c == &target) {
                let offset = s.list_state_offset_for_test();
                let expected = target_idx
                    .saturating_sub(1)
                    .min(flat.len().saturating_sub(3));
                assert_eq!(
                    offset,
                    expected,
                    "offset must place cursor in upper third (target at {target_idx}, \
                    flat.len={})",
                    flat.len()
                );
            } else {
                panic!("target Field(1) not found in flat_items after nav; flat={flat:?}");
            }
        }
    }

    // -------------------------------------------------------------------------
    // 5.4 — Escape during pending navigation clears state; cursor stays.
    // -------------------------------------------------------------------------
    #[test]
    fn escape_during_pending_nav_clears_state_cursor_stays() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());
        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        assert!(
            app.pending_navigation.is_some(),
            "must be pending before Esc"
        );
        // Mirror run_loop phase 4: arms the spinner *and* its minimum-display
        // timer, so the post-Escape assertions below prove an *instant* clear
        // against a genuinely armed timer (not a spinner that was never on).
        app.update_spinner_state();

        // Escape cancels navigation.
        app.handle_input(InputEvent::Escape);

        assert!(
            app.pending_navigation.is_none(),
            "pending_navigation must be cleared"
        );
        assert_eq!(
            app.spinner.state(),
            SpinnerState::Idle,
            "spinner must be idle"
        );
        assert!(
            app.spinner.loading_until().is_none(),
            "explicit cancellation must disarm the minimum-display timer, not \
            hold a stale 'Navigating to pin' for up to 400 ms"
        );

        // Cursor stays at last resolved step (Var(0)).
        let ss = app.stack_state.as_ref().unwrap();
        let cursor = ss.cursor();
        assert!(
            matches!(
                cursor,
                RenderCursor::At(p) if matches!(
                    p.segments().last(),
                    Some(PathSegment::Var(_))
                )
            ),
            "cursor must remain at last resolved step (Var), got: {cursor:?}"
        );
    }

    // -------------------------------------------------------------------------
    // 5.5 — Walk completes in one pass when all steps are already cached.
    // -------------------------------------------------------------------------
    #[test]
    fn walk_completes_in_one_pass_when_steps_cached() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);

        // Navigate to StackFrames to open stack, then pre-expand object 42.
        app.handle_input(InputEvent::Enter);
        app.handle_input(InputEvent::Enter); // expand frame
        let exp_path_42 = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        app.start_object_expansion(42, exp_path_42, JobPriority::Interactive);
        drain(&mut app, &spawner);

        // Object 42 is now Expanded — walk should complete without deferral.
        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        // run_loop step 4 for this tick: the walk never deferred, so the
        // recompute sees no pending work and must leave the spinner off.
        app.update_spinner_state();

        // No pending navigation — walk completed synchronously.
        assert!(
            app.pending_navigation.is_none(),
            "no pending_navigation when all steps are cached"
        );
        assert_eq!(
            app.spinner.state(),
            SpinnerState::Idle,
            "spinner must be idle after sync completion"
        );
        assert!(
            app.spinner.loading_until().is_none(),
            "a synchronous walk must not arm the minimum-display timer"
        );
        let ss = app.stack_state.as_ref().unwrap();
        assert_eq!(
            ss.cursor(),
            &RenderCursor::At(
                NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                    .field(FieldIdx(1))
                    .build()
            ),
            "cursor must be at Field(1)"
        );
    }

    // -------------------------------------------------------------------------
    // 5.6 — In-frame continuation cap: walk yields after 10 consecutive steps.
    // -------------------------------------------------------------------------
    #[test]
    fn in_frame_cap_yields_after_10_steps() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        // StubEngine default: any object → [x:Int, child:ObjectRef(999)].
        // object 999 → field 1 = ObjectRef(999) again (self-referential via default).
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);

        // Open stack + pre-expand 42 and 999 so all Field hops are cached.
        app.handle_input(InputEvent::Enter);
        app.handle_input(InputEvent::Enter); // expand frame 10
        let exp_path_42 = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        app.start_object_expansion(42, exp_path_42, JobPriority::Interactive);
        drain(&mut app, &spawner);
        let exp_path_999 = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
            .field(FieldIdx(1))
            .build();
        app.start_object_expansion(999, exp_path_999, JobPriority::Interactive);
        drain(&mut app, &spawner);
        // Path-based expansion: 999 must be marked Expanded
        // at each intermediate depth so the walk can proceed
        // without deferring for async expansion.
        {
            let ss = app.stack_state.as_mut().unwrap();
            for depth in 2..=8 {
                let mut b = NavigationPathBuilder::new(FrameId(10), VarIdx(0));
                for _ in 0..depth {
                    b = b.field(FieldIdx(1));
                }
                ss.expansion
                    .expansion_phases
                    .insert(b.build(), ExpansionPhase::Expanded);
            }
        }

        // Build path: Frame(10) → Var(0) → Field(1) × 9 = 11 segments total.
        // Steps: Frame=1, Var=2, then 9 Fields → step_count=10 before Field[9].
        // At segment index 10 (Field[9]): step_count=10 ≥ 10 → yield with Continue.
        let nav_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
            .field(FieldIdx(1))
            .field(FieldIdx(1))
            .field(FieldIdx(1))
            .field(FieldIdx(1))
            .field(FieldIdx(1))
            .field(FieldIdx(1))
            .field(FieldIdx(1))
            .field(FieldIdx(1))
            .field(FieldIdx(1))
            .build();
        let pin_key = crate::favorites::PinKey {
            thread_id: ThreadId(1),
            thread_name: "main".to_string(),
            nav_path,
        };
        app.pinned.push(crate::favorites::PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "deep".to_string(),
            snapshot: crate::favorites::PinnedSnapshot::Primitive {
                value_label: "x".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: pin_key,
        });
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);

        // Should have yielded with Continue (not async expansion/page).
        let pending = app.pending_navigation.as_ref();
        assert!(pending.is_some(), "must yield after 10 steps");
        assert_eq!(
            pending.unwrap().awaited,
            AwaitedResource::Continue,
            "must yield with Continue variant after in-frame cap"
        );
    }

    // -------------------------------------------------------------------------
    // 5.7 — Stale context triggers retry with original_path.
    // -------------------------------------------------------------------------
    #[test]
    fn stale_prereq_triggers_retry_with_original_path() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        // Default engine: 42→[x,child:999], 999→[x,child:999]
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);

        // Pin: Frame(10) → Var(0) → Field(1) → Field(0)
        // Field(1) on 42 = child(999); Field(0) on 999 = x(Int)
        let pin_key = crate::favorites::PinKey {
            thread_id: ThreadId(1),
            thread_name: "main".to_string(),
            nav_path: NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                .field(FieldIdx(1))
                .field(FieldIdx(0))
                .build(),
        };
        app.pinned.push(crate::favorites::PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "var[0].child.x".to_string(),
            snapshot: crate::favorites::PinnedSnapshot::Primitive {
                value_label: "0".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: pin_key,
        });
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        // Step 1: NavigateToSource → defers waiting for ObjectExpansion(42).
        app.handle_input(InputEvent::NavigateToSource);
        assert!(
            matches!(
                app.pending_navigation.as_ref().map(|p| &p.awaited),
                Some(AwaitedResource::ObjectExpansion(42))
            ),
            "must await expansion of 42"
        );

        // Step 2: 42 expands → resume → processes Field(1), prereq_expanded=[42],
        // then hits Field(0) on 999 → defers waiting for ObjectExpansion(999).
        // Release and poll only once — 42's expansion resolves and resume
        // immediately re-defers on 999, which must NOT be released yet.
        spawner.release_all();
        app.poll_expansions();

        assert!(
            matches!(
                app.pending_navigation.as_ref().map(|p| &p.awaited),
                Some(AwaitedResource::ObjectExpansion(999))
            ),
            "must await expansion of 999 at second step; pending={:?}",
            app.pending_navigation.as_ref().map(|p| &p.awaited)
        );
        // prereq_expanded must contain path for 42.
        let p42 = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert!(
            app.pending_navigation
                .as_ref()
                .unwrap()
                .prereq_expanded
                .contains(&p42),
            "prereq_expanded must include path for 42"
        );

        // Step 3: Simulate stale context — collapse object 42.
        app.stack_state.as_mut().unwrap().collapse_object(&p42);

        // Step 4: 999 expands → resume detects 42 is no longer Expanded → stale.
        drain(&mut app, &spawner);

        assert_eq!(
            app.ui_status.as_deref(),
            Some("Pin context changed, retrying..."),
            "must show stale context message"
        );
    }

    // -------------------------------------------------------------------------
    // 5.8 — Async expansion failure terminates walk and shows error.
    // -------------------------------------------------------------------------
    #[test]
    fn async_expansion_failure_clears_nav_and_shows_error() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(42, None); // force expansion failure
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        assert!(app.pending_navigation.is_some(), "must defer before poll");

        // run_loop step 4 of the deferring tick: the walk is pending, so the
        // recompute turns the spinner on and arms the minimum-display timer.
        app.update_spinner_state();
        assert_eq!(
            app.spinner.state(),
            SpinnerState::NavigatingToPin,
            "deferred walk must show the navigating spinner"
        );
        assert!(
            app.spinner.loading_until().is_some(),
            "deferred walk must arm the minimum-display timer"
        );

        drain(&mut app, &spawner);

        assert!(
            app.pending_navigation.is_none(),
            "pending_navigation must be cleared on failure"
        );
        assert_ne!(
            app.spinner.state(),
            SpinnerState::Idle,
            "spinner holds for the minimum display even once the walk failed"
        );

        // Expire the minimum-display timer deterministically, then run the
        // tick that must switch the spinner off.
        app.spinner.expire_min_display();
        app.update_spinner_state();
        assert_eq!(
            app.spinner.state(),
            SpinnerState::Idle,
            "spinner must be off after failure"
        );
        assert!(
            app.spinner.loading_until().is_none(),
            "minimum-display timer must be disarmed after failure"
        );
        assert!(
            app.ui_status
                .as_deref()
                .is_some_and(|s| s.contains("Failed to navigate")),
            "ui_status must contain failure message; got: {:?}",
            app.ui_status
        );
    }

    // -------------------------------------------------------------------------
    // 5.9 — Spam g cancels old navigation and starts new one (RT-A1).
    // -------------------------------------------------------------------------
    #[test]
    fn second_navigate_to_source_cancels_first() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let mut app = App::new(engine, "test.hprof".to_string(), Keymap::default());

        let path1 = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
            .field(FieldIdx(0))
            .build();
        let path2 = NavigationPathBuilder::new(FrameId(10), VarIdx(0))
            .field(FieldIdx(1))
            .build();

        let key1 = crate::favorites::PinKey {
            thread_id: ThreadId(1),
            thread_name: "main".to_string(),
            nav_path: path1,
        };
        let key2 = crate::favorites::PinKey {
            thread_id: ThreadId(1),
            thread_name: "main".to_string(),
            nav_path: path2.clone(),
        };

        let make_item = |k: crate::favorites::PinKey| crate::favorites::PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "pin".to_string(),
            snapshot: crate::favorites::PinnedSnapshot::Primitive {
                value_label: "v".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: k,
        };

        app.pinned.push(make_item(key1));
        app.pinned.push(make_item(key2));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        // Navigate to pin1 → defers.
        app.handle_input(InputEvent::NavigateToSource);
        let first_pending = app
            .pending_navigation
            .as_ref()
            .map(|p| p.original_path.clone());
        assert!(first_pending.is_some(), "must be pending after first nav");

        // Select pin2 and navigate again → must cancel pin1 nav.
        // After NavigateToSource, focus=StackFrames; restore Favorites to move its cursor.
        app.focus = Focus::Favorites;
        app.handle_input(InputEvent::Down); // select pin2 in favorites
        app.handle_input(InputEvent::NavigateToSource);

        let second_pending = app.pending_navigation.as_ref();
        assert!(second_pending.is_some(), "must be pending after second nav");
        assert_ne!(
            second_pending.map(|p| p.original_path.clone()),
            first_pending,
            "second nav must use path2, not path1"
        );
        assert_eq!(
            second_pending.unwrap().original_path,
            path2,
            "second nav must use path2"
        );
    }

    // -------------------------------------------------------------------------
    // 5.10 — Empty remaining_path on resume → walk treated as complete.
    // -------------------------------------------------------------------------
    #[test]
    fn single_deferred_segment_completes_on_resume() {
        // Path: Frame(10) → Var(0) → CollectionEntry(889, 1)
        // Var(0) is directly a collection — CollectionEntry is the last segment.
        let frames = vec![make_frame(10)];
        let vars = vec![VariableInfo {
            index: 0,
            value: FieldValue::ObjectRef {
                id: 889,
                class_name: "Object[]".to_string(),
                entry_count: Some(3),
                inline_value: None,
            },
        }];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);

        let pin_key = crate::favorites::PinKey {
            thread_id: ThreadId(1),
            thread_name: "main".to_string(),
            nav_path: NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                .collection_entry(CollectionId(889), EntryIdx(1))
                .build(),
        };
        app.pinned.push(crate::favorites::PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "var[0][1]".to_string(),
            snapshot: crate::favorites::PinnedSnapshot::Primitive {
                value_label: "v".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: pin_key,
        });
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);

        // CollectionEntry(889,1) is the only deferred segment → remaining_path=[CE].
        assert!(
            matches!(
                app.pending_navigation.as_ref().map(|p| &p.awaited),
                Some(AwaitedResource::CollectionPage(889))
            ),
            "must await collection page for 889"
        );
        assert_eq!(
            app.pending_navigation
                .as_ref()
                .unwrap()
                .remaining_path
                .len(),
            1,
            "remaining_path must hold exactly the CollectionEntry segment"
        );

        // Poll until the page loads and walk resumes.
        drain(&mut app, &spawner);

        assert!(
            app.pending_navigation.is_none(),
            "pending_navigation must be None after walk completes"
        );
        assert_eq!(
            app.stack_state.as_ref().unwrap().cursor(),
            &RenderCursor::At(
                NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                    .collection_entry(CollectionId(889), EntryIdx(1))
                    .build()
            ),
            "cursor must land on collection entry"
        );
    }

    // -------------------------------------------------------------------------
    // 5.11 — Poll resume uses pending thread_id, not selected_serial.
    // -------------------------------------------------------------------------
    #[test]
    fn poll_resume_uses_pending_thread_id_not_selection() {
        // Two threads: main (serial=1, frame=10), worker (serial=2, frame=20).
        let frames1 = vec![make_frame(10)];
        let frames2 = vec![make_frame(20)];
        let engine = StubEngine::with_thread_specific_frames(
            &["main", "worker"],
            &[(1, frames1), (2, frames2)],
        )
        .with_vars(10, vec![make_obj_var(0, 42)])
        .with_vars(20, vec![make_obj_var(0, 55)]);

        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.pinned.push(crate::favorites::PinnedItem {
            thread_name: "main".to_string(),
            frame_label: "Thread.run()".to_string(),
            item_label: "pin".to_string(),
            snapshot: crate::favorites::PinnedSnapshot::Primitive {
                value_label: "v".to_string(),
            },
            local_collapsed: HashSet::new(),
            hidden_fields: HashSet::new(),
            show_hidden: false,
            key: crate::favorites::PinKey {
                thread_id: ThreadId(1),
                thread_name: "main".to_string(),
                nav_path: NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                    .field(FieldIdx(1))
                    .build(),
            },
        });
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        // NavigateToSource for "main" thread → defers on ObjectExpansion(42).
        app.handle_input(InputEvent::NavigateToSource);
        assert!(
            app.pending_navigation
                .as_ref()
                .is_some_and(|p| p.thread_id == 1),
            "pending thread_id must be 1 (main)"
        );

        // Switch selected thread to "worker" (serial=2).
        app.handle_input(InputEvent::Escape); // back to ThreadList (if needed)
        app.focus = Focus::ThreadList;
        app.handle_input(InputEvent::Down); // select worker
        assert_eq!(app.thread_list.selected_serial(), Some(2));

        // Poll: expansion of 42 completes; resume must navigate to main's stack.
        drain(&mut app, &spawner);

        assert!(
            app.pending_navigation.is_none(),
            "walk must complete for main thread"
        );
        // Stack state should show main's frame (frame_id=10), not worker's (20).
        let ss = app.stack_state.as_ref().unwrap();
        assert!(
            ss.frames().iter().any(|f| f.frame_id == 10),
            "stack must show main thread frames after resume"
        );
    }

    // -------------------------------------------------------------------------
    // 5.12 — Integration: App + PinnedItem + NavigateToSource + viewport offset.
    // -------------------------------------------------------------------------
    #[test]
    fn integration_navigate_to_source_positions_cursor_and_scroll() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);

        // Set small visible height so scroll offset is non-trivial.
        app.handle_input(InputEvent::Enter);
        app.handle_input(InputEvent::Enter); // expand frame
        if let Some(s) = &mut app.stack_state {
            s.set_visible_height(3);
        }
        app.focus = Focus::Favorites;

        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();

        app.handle_input(InputEvent::NavigateToSource);
        // run_loop step 4 of the deferring tick: arms the spinner + timer.
        app.update_spinner_state();
        assert_eq!(
            app.spinner.state(),
            SpinnerState::NavigatingToPin,
            "deferred walk must show the navigating spinner"
        );
        assert!(
            app.spinner.loading_until().is_some(),
            "deferred walk must arm the minimum-display timer"
        );

        drain(&mut app, &spawner);

        assert!(
            app.pending_navigation.is_none(),
            "no pending navigation after completion"
        );
        assert_ne!(
            app.spinner.state(),
            SpinnerState::Idle,
            "spinner holds for the minimum display even once the walk completed"
        );

        // Expire the minimum-display timer deterministically, then run the
        // tick that must switch the spinner off.
        app.spinner.expire_min_display();
        app.update_spinner_state();
        assert_eq!(
            app.spinner.state(),
            SpinnerState::Idle,
            "spinner must be off"
        );
        assert!(
            app.spinner.loading_until().is_none(),
            "minimum-display timer must be disarmed after completion"
        );

        let ss = app.stack_state.as_ref().unwrap();
        let target = RenderCursor::At(
            NavigationPathBuilder::new(FrameId(10), VarIdx(0))
                .field(FieldIdx(1))
                .build(),
        );
        assert_eq!(ss.cursor(), &target, "cursor must be at Field(1)");

        // Scroll offset: target is in flat_items at some index, offset ≤ index.
        let flat = ss.flat_items();
        if let Some(idx) = flat.iter().position(|c| c == &target) {
            let offset = ss.list_state_offset_for_test();
            assert!(
                offset <= idx,
                "offset {offset} must be ≤ target index {idx}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // R2 (TUI-02) — locks run_loop's step order: input is handled BEFORE the
    // polls, so an Escape cancels a deferred go-to-pin walk before a poll can
    // resume it. This guards the App-level invariant ahead of the Task 11
    // move of `run_loop` to its own module.
    // -------------------------------------------------------------------------
    #[test]
    fn escape_before_poll_prevents_navigation_resume() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        // NavigateToSource defers on ObjectExpansion(42) — a real deferred
        // walk (queued job on the manual spawner), not a hand-assigned
        // `pending_navigation`.
        app.handle_input(InputEvent::NavigateToSource);
        assert!(
            app.pending_navigation.is_some(),
            "precondition: nav deferred"
        );
        assert_eq!(
            app.pending_navigation.as_ref().unwrap().awaited,
            AwaitedResource::ObjectExpansion(42),
            "must be awaiting expansion of object 42"
        );

        // The awaited job's result is now ready to be delivered, but no poll
        // has consumed it yet — it sits in the manual spawner's queue.
        assert!(spawner.release_next(), "one job was queued");

        // Order under test: Escape (input) BEFORE polls (run_loop step 1 vs 2).
        app.focus = Focus::StackFrames;
        app.handle_input(InputEvent::Escape);
        assert!(
            app.pending_navigation.is_none(),
            "Escape must cancel the deferred walk",
        );

        // A poll arriving after the cancel must NOT resume navigation.
        app.poll_cycle();
        assert!(
            app.pending_navigation.is_none(),
            "a post-cancel poll must not resurrect the walk",
        );
    }

    // -------------------------------------------------------------------------
    // Branch review MAJ-1→3 — cancelling a deferred go-to-pin walk must undo
    // *everything* the defer put in place: the pending entry, the phase it set
    // on the node, the walker and chunk placeholder it spawned, and
    // `pending_navigation` itself. Dropping only the pending entry leaves a
    // frozen `Loading` node, an orphan walker, or a permanent spinner.
    // -------------------------------------------------------------------------

    /// MAJ-1: past the 200 ms threshold the poll marks the awaited node
    /// `Loading`. Escape must take it back to `Collapsed` — nothing else ever
    /// will (no pending entry can deliver, and `command_for` returns `None`
    /// for Expand/Toggle on `Loading`), so the node would be stuck and
    /// unexpandable.
    #[test]
    fn escape_during_nav_resets_the_awaited_objects_loading_phase() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, _spawner) = app_with_manual_spawner(engine);
        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        let path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();

        // The expansion outlives the spinner threshold: the node goes Loading.
        cross_loading_threshold(&mut app);
        app.poll_expansions();
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&path),
            ExpansionPhase::Loading,
            "precondition: the awaited node is showing the loading indicator"
        );

        app.focus = Focus::StackFrames;
        app.handle_input(InputEvent::Escape);

        assert!(app.async_ops.pending_expansions.is_empty());
        assert_eq!(
            app.stack_state
                .as_ref()
                .unwrap()
                .expansion_state_for_path(&path),
            ExpansionPhase::Collapsed,
            "cancelling must clear the phase the defer set, not just the \
             pending entry — otherwise the node stays 'Loading...' forever"
        );
    }

    /// MAJ-2: the walk itself opened the collection (placeholder chunk map +
    /// walker). Escape must tear that down, or the walker keeps iterating the
    /// collection the user just gave up on — holding an engine slot and forcing
    /// a redraw every tick.
    #[test]
    fn escape_during_nav_on_collection_cancels_the_walker_it_spawned() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 77)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, _spawner) = app_with_manual_spawner(engine);
        app.pinned
            .push(make_coll_entry_favorite_item("main", 10, 0, 77, 0));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        assert_eq!(
            app.pending_navigation.as_ref().unwrap().awaited,
            AwaitedResource::CollectionPage(77),
            "precondition: the walk deferred on the collection's first page"
        );
        assert_eq!(
            app.engine.spawn_walker_calls(),
            vec![77],
            "precondition: the walk opened the collection itself"
        );

        app.focus = Focus::StackFrames;
        app.handle_input(InputEvent::Escape);

        let collection_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        let ss = app.stack_state.as_ref().unwrap();
        assert!(app.async_ops.pending_pages.is_empty());
        assert_eq!(
            app.engine.cancel_walker_calls(),
            vec![77],
            "the walker the walk spawned must be cancelled"
        );
        assert!(
            !ss.expansion.collection_chunks.contains_key(&77),
            "the placeholder chunk map must go with it — it keeps the \
             collection node rendering as an open, empty node"
        );
        assert_eq!(
            ss.expansion_state_for_path(&collection_path),
            ExpansionPhase::Collapsed,
            "the phase the walk set on the collection node must be undone"
        );
    }

    /// MAJ-2, the other half: when the collection was already open (the user
    /// expanded it, and its walker is the user's), cancelling the walk must
    /// leave it alone — and only take back the chunk *it* put in `Loading`.
    #[test]
    fn escape_during_nav_keeps_a_preexisting_collection_and_resets_its_chunk() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 888)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // open the stack for thread 1

        // The user expands collection 888 (250 entries): eager page 0..100.
        let collection_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        app.start_collection(888, 250, collection_path, JobPriority::Interactive);
        spawner.release_all();
        app.poll_pages();

        // Now navigate to entry 150 — in the second chunk, not yet loaded.
        app.pinned
            .push(make_coll_entry_favorite_item("main", 10, 0, 888, 150));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;
        app.handle_input(InputEvent::NavigateToSource);
        assert_eq!(
            app.pending_navigation.as_ref().unwrap().awaited,
            AwaitedResource::CollectionPage(888),
            "precondition: the walk deferred on the chunk holding entry 150"
        );
        cross_loading_threshold(&mut app);
        app.poll_pages();
        assert!(
            matches!(
                app.stack_state
                    .as_ref()
                    .unwrap()
                    .expansion
                    .collection_chunks[&888]
                    .chunk_pages
                    .get(&100),
                Some(ChunkState::Loading)
            ),
            "precondition: the awaited chunk shows the loading indicator"
        );

        app.focus = Focus::StackFrames;
        app.handle_input(InputEvent::Escape);

        let ss = app.stack_state.as_ref().unwrap();
        let cc = &ss.expansion.collection_chunks[&888];
        assert!(
            app.engine.cancel_walker_calls().is_empty(),
            "the walker belongs to the user's own expansion — cancelling the \
             *walk* must not cancel it"
        );
        assert!(
            cc.eager_page.is_some(),
            "the pages the user already loaded must survive"
        );
        assert!(
            matches!(cc.chunk_pages.get(&100), Some(ChunkState::Collapsed)),
            "the chunk the walk put in Loading must fall back to Collapsed — \
             no pending page will ever fill it now"
        );
    }

    /// MAJ-3: the awaited resource can no longer deliver once the thread's
    /// in-flight work is dropped, so a surviving `pending_navigation` pins the
    /// spinner to "Navigating to pin" forever (and `is_animating` forces a
    /// redraw every tick).
    #[test]
    fn thread_switch_during_nav_clears_pending_navigation() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine =
            StubEngine::with_threads_and_frames(&["main", "worker"], frames).with_vars(10, vars);
        let (mut app, _spawner) = app_with_manual_spawner(engine);
        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        app.handle_input(InputEvent::NavigateToSource);
        assert!(
            app.pending_navigation.is_some(),
            "precondition: nav deferred"
        );
        app.update_spinner_state();
        assert_eq!(app.spinner.state(), SpinnerState::NavigatingToPin);

        // The user gives up waiting and opens another thread.
        app.open_stack_for_selected_thread(2);

        assert!(
            app.pending_navigation.is_none(),
            "the walk's awaited resource was just dropped with the thread's \
             in-flight work — the walk can never resume"
        );
        app.update_spinner_state();
        assert_eq!(
            app.spinner.state(),
            SpinnerState::Idle,
            "an abandoned walk must not leave the spinner running"
        );
    }
}

// =========================================================
// Story 11.1 — Loading indicator for slow operations
// =========================================================

mod spinner_state_tests {
    use super::*;
    use std::time::{Duration, Instant};

    // --- Task 1.3: threshold timing ---

    #[test]
    fn operation_under_threshold_never_shows_loading() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());
        let (tx, rx) = mpsc::channel();
        let path = NavigationPathBuilder::frame_only(FrameId(0));
        app.async_ops.pending_expansions.insert(
            path,
            PendingExpansion {
                rx,
                object_id: 1,
                started: Instant::now(),
                loading_shown: false,
                handle: JobHandle::detached(),
            },
        );
        // Immediately resolve — under 200ms.
        tx.send(Some(vec![])).unwrap();
        app.poll_expansions();
        // Expansion removed, loading_shown was never set.
        assert!(
            app.async_ops.pending_expansions.is_empty(),
            "expansion must be consumed"
        );
    }

    #[test]
    fn operation_over_threshold_shows_loading() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());
        let (_tx, rx) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let path = NavigationPathBuilder::frame_only(FrameId(0));
        app.async_ops.pending_expansions.insert(
            path.clone(),
            PendingExpansion {
                rx,
                object_id: 1,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: false,
                handle: JobHandle::detached(),
            },
        );
        app.poll_expansions();
        let pe = app.async_ops.pending_expansions.get(&path).unwrap();
        assert!(
            pe.loading_shown,
            "loading_shown must be true after threshold"
        );
    }

    // --- Task 2.8: two concurrent pending operations ---

    #[test]
    fn spinner_stays_when_one_of_two_operations_completes() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());

        let (tx1, rx1) = mpsc::channel();
        let path1 = NavigationPathBuilder::frame_only(FrameId(0));
        app.async_ops.pending_expansions.insert(
            path1,
            PendingExpansion {
                rx: rx1,
                object_id: 10,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: true,
                handle: JobHandle::detached(),
            },
        );

        let (_tx2, rx2) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let path2 = NavigationPathBuilder::new(FrameId(0), VarIdx(0)).build();
        app.async_ops.pending_expansions.insert(
            path2,
            PendingExpansion {
                rx: rx2,
                object_id: 20,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: true,
                handle: JobHandle::detached(),
            },
        );

        // Complete first operation.
        tx1.send(Some(vec![])).unwrap();
        app.poll_expansions();
        app.update_spinner_state();

        assert_eq!(
            app.spinner.state(),
            SpinnerState::Resolving,
            "spinner must stay Resolving while second op pending"
        );

        // Now complete the second.
        // tx2 was dropped (not sent), so it will be Disconnected.
        // Actually let's just drop the tx to disconnect:
        drop(_tx2);
        app.poll_expansions();
        // After minimum display time, spinner should clear.
        // Force loading_until to past.
        app.spinner.expire_min_display();
        app.update_spinner_state();

        assert_eq!(
            app.spinner.state(),
            SpinnerState::Idle,
            "spinner must be Idle when all ops complete"
        );
    }

    // --- Task 2.9: SpinnerState priority ---

    #[test]
    fn navigating_to_pin_takes_priority_over_resolving() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());

        // Simulate pending navigation.
        app.pending_navigation = Some(PendingNavigation {
            remaining_path: vec![],
            original_path: NavigationPathBuilder::frame_only(FrameId(0)),
            thread_id: 1,
            awaited: AwaitedResource::ObjectExpansion(99),
            prereq_expanded: vec![],
        });

        // Simulate a pending expansion with loading_shown.
        let (_tx, rx) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let path = NavigationPathBuilder::frame_only(FrameId(0));
        app.async_ops.pending_expansions.insert(
            path,
            PendingExpansion {
                rx,
                object_id: 99,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: true,
                handle: JobHandle::detached(),
            },
        );

        app.update_spinner_state();
        assert_eq!(
            app.spinner.state(),
            SpinnerState::NavigatingToPin,
            "NavigatingToPin must win over Resolving"
        );

        // Remove pending navigation.
        app.pending_navigation = None;
        app.update_spinner_state();
        assert_eq!(
            app.spinner.state(),
            SpinnerState::Resolving,
            "without nav, should be Resolving"
        );
    }

    // --- Task 2.10: spinner animation ---

    #[test]
    fn spinner_tick_divides_by_four_for_frame_index() {
        // tick=0  → frame 0
        // tick=3  → frame 0
        // tick=4  → frame 1
        // tick=39 → frame 9
        // tick=40 → frame 0 (wraps)
        let tick_0: u8 = 0;
        assert_eq!((tick_0 / 4) as usize % 10, 0);
        assert_eq!((3u8 / 4) as usize % 10, 0);
        assert_eq!((4u8 / 4) as usize % 10, 1);
        assert_eq!((39u8 / 4) as usize % 10, 9);
        assert_eq!((40u8 / 4) as usize % 10, 0);
    }

    #[test]
    fn spinner_tick_increments_when_not_idle() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());
        assert_eq!(app.spinner.tick(), 0);

        // Idle — tick should not increment in render.
        // We can't call render() in tests (no terminal), but
        // we can verify the guard logic directly:
        assert_eq!(app.spinner.state(), SpinnerState::Idle);

        // Set non-idle.
        app.spinner.force_state(SpinnerState::Resolving);
        app.spinner.advance();
        assert_eq!(app.spinner.tick(), 1);

        // Set back to Idle — should not increment.
        app.spinner.force_state(SpinnerState::Idle);
        app.spinner.advance();
        assert_eq!(app.spinner.tick(), 1, "tick must not change when Idle");
    }

    #[test]
    fn spinner_is_animating_reflects_idle_vs_non_idle() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());
        assert!(!app.spinner.is_animating(), "fresh spinner starts Idle");

        app.spinner.force_state(SpinnerState::Resolving);
        assert!(app.spinner.is_animating(), "Resolving must animate");

        app.spinner.force_state(SpinnerState::NavigatingToPin);
        assert!(app.spinner.is_animating(), "NavigatingToPin must animate");

        app.spinner.clear();
        assert!(!app.spinner.is_animating(), "clear() returns to Idle");
    }

    // --- Task 2.11: Escape behaviour ---

    #[test]
    fn escape_during_nav_removes_awaited_expansion() {
        let engine = StubEngine::with_threads_and_frames(&["main"], vec![make_frame(0)]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());
        app.open_stack_for_selected_thread(1);

        app.pending_navigation = Some(PendingNavigation {
            remaining_path: vec![],
            original_path: NavigationPathBuilder::frame_only(FrameId(0)),
            thread_id: 1,
            awaited: AwaitedResource::ObjectExpansion(42),
            prereq_expanded: vec![],
        });
        app.spinner.force_state(SpinnerState::NavigatingToPin);

        // Awaited expansion (oid=42) — will be removed on Escape.
        let (_tx1, rx1) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let path1 = NavigationPathBuilder::frame_only(FrameId(0));
        app.async_ops.pending_expansions.insert(
            path1,
            PendingExpansion {
                rx: rx1,
                object_id: 42,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: true,
                handle: JobHandle::detached(),
            },
        );

        app.handle_stack_frames_input(InputEvent::Escape);

        assert!(app.pending_navigation.is_none());
        assert!(
            !app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 42),
            "awaited expansion must be removed on cancel"
        );
        // No other pending ops → Idle.
        assert_eq!(app.spinner.state(), SpinnerState::Idle);
    }

    #[test]
    fn escape_during_nav_with_unrelated_ops_transitions_to_resolving() {
        let engine = StubEngine::with_threads_and_frames(&["main"], vec![make_frame(0)]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());
        app.open_stack_for_selected_thread(1);

        app.pending_navigation = Some(PendingNavigation {
            remaining_path: vec![],
            original_path: NavigationPathBuilder::frame_only(FrameId(0)),
            thread_id: 1,
            awaited: AwaitedResource::ObjectExpansion(42),
            prereq_expanded: vec![],
        });
        app.spinner.force_state(SpinnerState::NavigatingToPin);

        // Awaited expansion (removed on Escape).
        let (_tx1, rx1) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let path1 = NavigationPathBuilder::frame_only(FrameId(0));
        app.async_ops.pending_expansions.insert(
            path1,
            PendingExpansion {
                rx: rx1,
                object_id: 42,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: true,
                handle: JobHandle::detached(),
            },
        );

        // Unrelated expansion (oid=99) — survives Escape.
        let (_tx2, rx2) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let path2 = NavigationPathBuilder::new(FrameId(0), VarIdx(0)).build();
        app.async_ops.pending_expansions.insert(
            path2,
            PendingExpansion {
                rx: rx2,
                object_id: 99,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: true,
                handle: JobHandle::detached(),
            },
        );

        app.handle_stack_frames_input(InputEvent::Escape);

        assert!(app.pending_navigation.is_none());
        assert!(
            !app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 42),
            "awaited expansion must be removed"
        );
        assert!(
            app.async_ops
                .pending_expansions
                .values()
                .any(|pe| pe.object_id == 99),
            "unrelated expansion must survive"
        );
        // Escape clears instantly; the same tick's recompute (run_loop step 4)
        // restores Resolving for the surviving unrelated expansion.
        app.update_spinner_state();
        assert_eq!(
            app.spinner.state(),
            SpinnerState::Resolving,
            "unrelated pending op → Resolving"
        );
    }

    #[test]
    fn escape_during_nav_without_pending_ops_goes_idle() {
        let engine = StubEngine::with_threads_and_frames(&["main"], vec![make_frame(0)]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());
        app.open_stack_for_selected_thread(1);

        app.pending_navigation = Some(PendingNavigation {
            remaining_path: vec![],
            original_path: NavigationPathBuilder::frame_only(FrameId(0)),
            thread_id: 1,
            awaited: AwaitedResource::ObjectExpansion(42),
            prereq_expanded: vec![],
        });
        app.spinner.force_state(SpinnerState::NavigatingToPin);

        app.handle_stack_frames_input(InputEvent::Escape);

        assert_eq!(
            app.spinner.state(),
            SpinnerState::Idle,
            "must be Idle when no pending ops"
        );
    }

    #[test]
    fn escape_during_resolving_stays_resolving() {
        let engine = StubEngine::with_threads_and_frames(&["main"], vec![make_frame(0)]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());
        app.open_stack_for_selected_thread(1);

        app.spinner.force_state(SpinnerState::Resolving);
        // No pending_navigation — Escape won't trigger nav cancel.
        // It will try to collapse collection / go back to thread list.
        let before = app.spinner.state();
        app.handle_stack_frames_input(InputEvent::Escape);
        // Escape did not clear the spinner (background resolution).
        // Note: Escape may change focus, but spinner_state is
        // unchanged (no code path sets it to Idle for Resolving).
        // The only thing that clears Resolving is
        // update_spinner_state when all ops complete.
        // After Escape with no pending_navigation, the handler
        // falls through to collection collapse / focus change.
        // spinner_state is NOT touched.
        assert_eq!(
            app.spinner.state(),
            before,
            "Resolving must not be cleared by Escape"
        );
    }

    // --- Task 4.1: fast operation never shows loading ---

    #[test]
    fn fast_operation_loading_shown_stays_false() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());
        let (tx, rx) = mpsc::channel();
        let path = NavigationPathBuilder::frame_only(FrameId(0));
        app.async_ops.pending_expansions.insert(
            path.clone(),
            PendingExpansion {
                rx,
                object_id: 1,
                started: Instant::now(),
                loading_shown: false,
                handle: JobHandle::detached(),
            },
        );
        // Resolve immediately.
        tx.send(Some(vec![])).unwrap();
        // Before poll, loading_shown is false.
        assert!(
            !app.async_ops
                .pending_expansions
                .get(&path)
                .unwrap()
                .loading_shown,
            "loading_shown must start false"
        );
        app.poll_expansions();
        // After poll, expansion is removed (resolved).
        assert!(app.async_ops.pending_expansions.is_empty());
    }

    // --- Task 4.3 + 4.4: minimum display time ---

    #[test]
    fn minimum_spinner_duration_prevents_early_clear() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());

        // Simulate: spinner just turned on.
        app.spinner.clear();

        // Add a pending expansion that has loading_shown.
        let (_tx, rx) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let path = NavigationPathBuilder::frame_only(FrameId(0));
        app.async_ops.pending_expansions.insert(
            path,
            PendingExpansion {
                rx,
                object_id: 1,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: true,
                handle: JobHandle::detached(),
            },
        );

        // First update: Idle → Resolving, arms timer.
        app.update_spinner_state();
        assert_eq!(app.spinner.state(), SpinnerState::Resolving);
        assert!(app.spinner.loading_until().is_some());

        // Now remove the pending expansion (operation completed).
        app.async_ops.pending_expansions.clear();

        // Update again — timer not expired yet, spinner stays.
        app.update_spinner_state();
        assert_ne!(
            app.spinner.state(),
            SpinnerState::Idle,
            "spinner must stay visible during minimum display"
        );

        // Force timer to past.
        app.spinner.expire_min_display();
        app.update_spinner_state();
        assert_eq!(
            app.spinner.state(),
            SpinnerState::Idle,
            "spinner must clear after minimum display expires"
        );
        assert!(
            app.spinner.loading_until().is_none(),
            "loading_until must be reset to None"
        );
    }

    #[test]
    fn navigating_to_pin_also_arms_minimum_display_timer() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());
        app.spinner.clear();

        // Simulate pending navigation.
        app.pending_navigation = Some(PendingNavigation {
            remaining_path: vec![],
            original_path: NavigationPathBuilder::frame_only(FrameId(0)),
            thread_id: 1,
            awaited: AwaitedResource::ObjectExpansion(1),
            prereq_expanded: vec![],
        });

        app.update_spinner_state();
        assert_eq!(app.spinner.state(), SpinnerState::NavigatingToPin);
        assert!(
            app.spinner.loading_until().is_some(),
            "timer must arm for NavigatingToPin too"
        );
    }

    // R3 (TUI-02) — differs from `navigating_to_pin_also_arms_minimum_display_timer`,
    // which fakes `pending_navigation` by hand and passes today: this one drives the
    // REAL go-to-pin walk, whose direct `spinner_state` write masked the Idle→non-Idle
    // transition and left the minimum-display timer unarmed.
    #[test]
    fn navigating_spinner_arms_minimum_display_timer() {
        let frames = vec![make_frame(10)];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames).with_vars(10, vars);
        let (mut app, _spawner) = app_with_manual_spawner(engine);
        app.pinned
            .push(make_field_favorite_item("main", 10, 0, vec![1]));
        app.sync_favorites_selection();
        app.focus = Focus::Favorites;

        // Real deferred go-to-pin: defers on ObjectExpansion(42).
        app.handle_input(InputEvent::NavigateToSource);
        assert!(
            app.pending_navigation.is_some(),
            "precondition: the walk must defer"
        );

        // One tick of run_loop step 4.
        app.update_spinner_state();

        assert_eq!(app.spinner.state(), SpinnerState::NavigatingToPin);
        assert!(
            app.spinner.loading_until().is_some(),
            "Idle->NavigatingToPin must arm the minimum-display timer",
        );
    }

    #[test]
    fn resolving_to_navigating_does_not_reset_timer() {
        let engine = StubEngine::with_threads(&["main"]);
        let mut app = App::new(engine, "t.hprof".into(), Keymap::default());

        // Start in Resolving state with timer armed.
        let (_tx, rx) = mpsc::channel::<Option<Vec<FieldInfo>>>();
        let path = NavigationPathBuilder::frame_only(FrameId(0));
        app.async_ops.pending_expansions.insert(
            path,
            PendingExpansion {
                rx,
                object_id: 1,
                started: Instant::now() - EXPANSION_LOADING_THRESHOLD - Duration::from_millis(10),
                loading_shown: true,
                handle: JobHandle::detached(),
            },
        );
        app.spinner.force_state(SpinnerState::Idle);
        app.update_spinner_state();
        assert_eq!(app.spinner.state(), SpinnerState::Resolving);
        let timer_1 = app.spinner.loading_until();

        // Now add a pending navigation → transition to NavigatingToPin.
        app.pending_navigation = Some(PendingNavigation {
            remaining_path: vec![],
            original_path: NavigationPathBuilder::frame_only(FrameId(0)),
            thread_id: 1,
            awaited: AwaitedResource::ObjectExpansion(1),
            prereq_expanded: vec![],
        });
        app.update_spinner_state();
        assert_eq!(app.spinner.state(), SpinnerState::NavigatingToPin);
        // Timer must NOT have been reset.
        assert_eq!(
            app.spinner.loading_until(),
            timer_1,
            "timer must not reset on Resolving → NavigatingToPin"
        );
    }

    // --- Task 2.12: StatusBar renders each SpinnerState ---

    #[test]
    fn status_bar_renders_resolving_spinner() {
        use crate::views::status_bar::{SPINNER_CHARS, StatusBar};
        use ratatui::{Terminal, backend::TestBackend};
        let bar = StatusBar {
            filename: "t.hprof",
            thread_count: 1,
            selected: None,
            warning_count: 0,
            file_indexed_pct: None,
            last_warning: None,
            pinned_hidden_count: 0,
            spinner_state: SpinnerState::Resolving,
            spinner_tick: 0,
            walker_info: None,
            mem_skeleton: 0,
            mem_cache: 0,
            mem_max: 0,
        };
        let backend = TestBackend::new(200, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| f.render_widget(bar, f.area())).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol().to_string())
            .collect();
        assert!(
            content.contains("Resolving"),
            "Resolving text must appear; got: {content:?}"
        );
        let expected_char = SPINNER_CHARS[0];
        assert!(
            content.contains(expected_char),
            "spinner char must appear; got: {content:?}"
        );
    }

    #[test]
    fn status_bar_idle_shows_no_spinner_text() {
        use crate::views::status_bar::StatusBar;
        use ratatui::{Terminal, backend::TestBackend};
        let bar = StatusBar {
            filename: "t.hprof",
            thread_count: 1,
            selected: None,
            warning_count: 0,
            file_indexed_pct: None,
            last_warning: None,
            pinned_hidden_count: 0,
            spinner_state: SpinnerState::Idle,
            spinner_tick: 0,
            walker_info: None,
            mem_skeleton: 0,
            mem_cache: 0,
            mem_max: 0,
        };
        let backend = TestBackend::new(200, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| f.render_widget(bar, f.area())).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol().to_string())
            .collect();
        assert!(
            !content.contains("Resolving") && !content.contains("Navigating to pin"),
            "no spinner text when Idle; got: {content:?}"
        );
    }
}

// === Story 13.1: Static section toggle keyboard tests ===

mod static_section_toggle_tests {
    use super::*;

    fn make_static_toggle_app() -> (App<StubEngine>, Arc<ManualSpawner>) {
        let frames = vec![{
            let mut f = make_frame(10);
            f.has_variables = true;
            f
        }];
        let vars = vec![make_obj_var(0, 42)];
        let engine = StubEngine::with_threads_and_frames(&["main"], frames)
            .with_vars(10, vars)
            .with_expand(
                42,
                Some(vec![FieldInfo {
                    name: "x".to_string(),
                    value: FieldValue::Int(1),
                }]),
            )
            .with_class_of(42, 500)
            .with_static_fields(
                500,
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
        app_with_manual_spawner(engine)
    }

    fn nav_to_section_header(app: &mut App<StubEngine>, spawner: &ManualSpawner) {
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame
        app.handle_input(InputEvent::Down); // → OnVar
        app.handle_input(InputEvent::Enter); // expand object 42
        drain(app, spawner);
        app.handle_input(InputEvent::Down); // → field x
        app.handle_input(InputEvent::Down); // → SectionHeader
    }

    #[test]
    fn enter_toggles_static_section() {
        let (mut app, spawner) = make_static_toggle_app();
        nav_to_section_header(&mut app, &spawner);
        assert!(
            matches!(
                app.stack_state.as_ref().unwrap().cursor(),
                RenderCursor::SectionHeader(_)
            ),
            "cursor must be on SectionHeader"
        );
        // Enter → expand
        app.handle_input(InputEvent::Enter);
        let parent_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert!(
            app.stack_state
                .as_ref()
                .unwrap()
                .is_static_section_expanded(&parent_path),
            "static section must be expanded after Enter"
        );
        // Enter again → collapse
        app.handle_input(InputEvent::Enter);
        assert!(
            !app.stack_state
                .as_ref()
                .unwrap()
                .is_static_section_expanded(&parent_path),
            "static section must be collapsed after second Enter"
        );
    }

    #[test]
    fn left_on_expanded_collapses_without_parent_nav() {
        let (mut app, spawner) = make_static_toggle_app();
        nav_to_section_header(&mut app, &spawner);
        app.handle_input(InputEvent::Enter); // expand
        // Cursor stays on SectionHeader after toggle
        assert!(
            matches!(
                app.stack_state.as_ref().unwrap().cursor(),
                RenderCursor::SectionHeader(_)
            ),
            "cursor on header after expand"
        );
        app.handle_input(InputEvent::Left); // collapse
        let parent_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert!(
            !app.stack_state
                .as_ref()
                .unwrap()
                .is_static_section_expanded(&parent_path),
            "section must be collapsed after Left"
        );
        // Cursor still on SectionHeader (not parent)
        assert!(
            matches!(
                app.stack_state.as_ref().unwrap().cursor(),
                RenderCursor::SectionHeader(_)
            ),
            "cursor must stay on header, got: {:?}",
            app.stack_state.as_ref().unwrap().cursor()
        );
    }

    #[test]
    fn left_on_collapsed_navigates_to_parent() {
        let (mut app, spawner) = make_static_toggle_app();
        nav_to_section_header(&mut app, &spawner);
        // Section is collapsed by default
        app.handle_input(InputEvent::Left);
        // Should navigate to the object row (depth-2 path), not the frame (depth-1)
        let cursor = app.stack_state.as_ref().unwrap().cursor().clone();
        assert!(
            matches!(&cursor, RenderCursor::At(p) if p.segments().len() == 2),
            "cursor must be on object row (depth 2): {:?}",
            cursor
        );
    }

    #[test]
    fn right_on_collapsed_section_expands() {
        let (mut app, spawner) = make_static_toggle_app();
        nav_to_section_header(&mut app, &spawner);
        app.handle_input(InputEvent::Right);
        let parent_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert!(
            app.stack_state
                .as_ref()
                .unwrap()
                .is_static_section_expanded(&parent_path),
            "section must be expanded after Right on collapsed header"
        );
    }

    #[test]
    fn right_on_expanded_section_is_noop() {
        let (mut app, spawner) = make_static_toggle_app();
        nav_to_section_header(&mut app, &spawner);
        app.handle_input(InputEvent::Enter); // expand
        app.handle_input(InputEvent::Right); // no-op
        let parent_path = NavigationPathBuilder::new(FrameId(10), VarIdx(0)).build();
        assert!(
            app.stack_state
                .as_ref()
                .unwrap()
                .is_static_section_expanded(&parent_path),
            "section must still be expanded after Right on already-expanded header"
        );
        assert!(
            matches!(
                app.stack_state.as_ref().unwrap().cursor(),
                RenderCursor::SectionHeader(_)
            ),
            "cursor must stay on SectionHeader after no-op Right: {:?}",
            app.stack_state.as_ref().unwrap().cursor()
        );
    }

    #[test]
    fn flat_and_display_alignment_after_toggle() {
        let (mut app, spawner) = make_static_toggle_app();
        nav_to_section_header(&mut app, &spawner);
        // Before toggle (collapsed)
        let s = app.stack_state.as_ref().unwrap();
        assert_eq!(
            s.flat_items().len(),
            s.build_items().len(),
            "flat/display alignment when collapsed"
        );
        // After toggle (expanded)
        app.handle_input(InputEvent::Enter);
        let s = app.stack_state.as_ref().unwrap();
        assert_eq!(
            s.flat_items().len(),
            s.build_items().len(),
            "flat/display alignment when expanded"
        );
        // After second toggle (re-collapsed)
        app.handle_input(InputEvent::Enter);
        let s = app.stack_state.as_ref().unwrap();
        assert_eq!(
            s.flat_items().len(),
            s.build_items().len(),
            "flat/display alignment when re-collapsed"
        );
    }
}

mod dirty_flag {
    //! Tests for the redraw dirty-flag (TUI-06): `poll_cycle` reports whether
    //! the next frame would show anything the current one does not. A missing
    //! `true` freezes the UI, so each test pins one source of change.
    use super::*;

    /// Thread `main`, one frame with a single expandable `ObjectRef` var (42).
    fn engine_with_one_expandable_var() -> StubEngine {
        let mut frame = make_frame(10);
        frame.has_variables = true;
        StubEngine::with_threads_and_frames(&["main"], vec![frame])
            .with_vars(10, vec![make_obj_var(0, 42)])
            .with_expand(
                42,
                Some(vec![FieldInfo {
                    name: "x".to_string(),
                    value: FieldValue::Int(42),
                }]),
            )
    }

    /// Enters the stack, expands frame 10, moves onto the `ObjectRef` var and
    /// presses Enter — the key sequence the expansion tests already use.
    fn open_thread_and_expand_first_object(app: &mut App<StubEngine>) {
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0} (ObjectRef 42)
        app.handle_input(InputEvent::Enter); // start_object_expansion(42)
    }

    /// Collection id whose walker the walker-completion test drives.
    const WALKED_CID: u64 = 888;

    /// App with collection 888 open and its walker reporting progress.
    fn app_with_walker_in_progress() -> (App<StubEngine>, Arc<ManualSpawner>) {
        let mut frame = make_frame(10);
        frame.has_variables = true;
        let vars = vec![VariableInfo {
            index: 0,
            value: FieldValue::ObjectRef {
                id: WALKED_CID,
                class_name: "Object[]".to_string(),
                entry_count: Some(250),
                inline_value: None,
            },
        }];
        let engine =
            StubEngine::with_threads_and_frames(&["main"], vec![frame]).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0} (collection 888)
        app.handle_input(InputEvent::Enter); // open collection, spawns walker(888)
        drain(&mut app, &spawner);
        app.engine.set_walker_progress(WALKED_CID, Some(120));
        (app, spawner)
    }

    /// Drops the walker's progress back to `None`, as the engine does on the
    /// tick its last batch is ingested.
    fn finish_walker(app: &mut App<StubEngine>) {
        app.engine.set_walker_progress(WALKED_CID, None);
    }

    /// Pushes an engine warning after construction. `Arc::get_mut` succeeds
    /// because no background job holds a clone of the engine at rest.
    fn push_engine_warning(app: &mut App<StubEngine>, msg: &str) {
        Arc::get_mut(&mut app.engine)
            .expect("engine is uniquely owned while no job is in flight")
            .push_warning(msg);
    }

    /// An idle tick mutates nothing: no reason to redraw. This is the core of
    /// TUI-06 — and it is testable without a `TestBackend` since `poll_cycle`
    /// exists.
    #[test]
    fn idle_poll_cycle_reports_nothing_to_redraw() {
        let (mut app, _spawner) = app_with_manual_spawner(StubEngine::with_threads(&["main"]));
        app.poll_cycle(); // first tick: may mutate (initial engine status key)
        assert!(!app.poll_cycle(), "an idle tick must change nothing");
    }

    /// A landed expansion is a mutation: the frame must be repainted.
    #[test]
    fn landed_expansion_makes_poll_cycle_dirty() {
        let (mut app, spawner) = app_with_manual_spawner(engine_with_one_expandable_var());
        app.poll_cycle(); // prime the engine status key: only the expansion may dirty
        open_thread_and_expand_first_object(&mut app);
        spawner.release_all();
        assert!(
            app.poll_cycle(),
            "an applied expansion must request a redraw"
        );
    }

    /// The transient status expires on its own: `expire_transient_status` drops
    /// it once — a last draw erases the message — then rest is silent again.
    #[test]
    fn transient_status_expiry_is_dirty_exactly_once() {
        let (mut app, _spawner) = app_with_manual_spawner(StubEngine::with_threads(&["main"]));
        app.poll_cycle(); // prime the engine status key
        app.set_status("test".to_string());
        app.ui_status_since = Some(Instant::now() - STATUS_TTL - Duration::from_millis(1));
        assert!(app.poll_cycle(), "expiry must trigger one last draw");
        assert!(app.ui_status.is_none(), "the message must be gone");
        assert!(!app.poll_cycle(), "then rest is silent again");
    }

    /// R1(a) — the tick a walker finishes must repaint: the "Pre-walking…" line
    /// disappears and the final memory figure shows, with no input.
    ///
    /// Both edges of `walker_info` repaint immediately; the progress counter in
    /// between is animation, and is throttled (see the cadence test below).
    #[test]
    fn walker_completion_makes_poll_cycle_dirty() {
        let (mut app, _spawner) = app_with_walker_in_progress();
        assert!(
            app.poll_cycle(),
            "the None → Some edge of walker_info must request a redraw"
        );
        finish_walker(&mut app);
        assert!(
            app.poll_cycle(),
            "the Some → None edge of walker_info must request a redraw"
        );
    }

    /// The walk's progress counter is an animation, not a mutation: repainting
    /// it every 16 ms tick is what froze the TUI on Windows, where a console
    /// flush costs ~80 ms while the pool saturates the machine. The counter is
    /// throttled to [`WALKER_PROGRESS_REDRAW_INTERVAL`]; between two of those,
    /// an otherwise-idle tick during a walk must report nothing to redraw.
    #[test]
    fn walker_progress_redraw_is_throttled_during_the_walk() {
        let (mut app, _spawner) = app_with_walker_in_progress();
        assert!(app.poll_cycle(), "the walker's first tick repaints");
        assert!(
            !app.poll_cycle(),
            "an idle tick during a walk must NOT repaint: it would pin the \
             loop at 60 Hz against an 80 ms console flush"
        );
        app.last_walker_redraw =
            Some(Instant::now() - WALKER_PROGRESS_REDRAW_INTERVAL - Duration::from_millis(1));
        assert!(
            app.poll_cycle(),
            "once the interval has elapsed, the counter advances again"
        );
    }

    /// R1(b) — an engine warning arriving at rest must show without an input.
    #[test]
    fn engine_warning_at_rest_makes_poll_cycle_dirty() {
        let (mut app, _spawner) = app_with_manual_spawner(StubEngine::with_threads(&["main"]));
        app.poll_cycle();
        assert!(!app.poll_cycle(), "at rest");
        push_engine_warning(&mut app, "degraded");
        assert!(app.poll_cycle(), "an engine warning must request a redraw");
    }

    /// The tick the spinner returns to Idle must repaint: nothing else in
    /// `poll_cycle` reports it (`is_animating` is already false by then), so
    /// without `update_spinner_state`'s `true` the last braille frame would
    /// stay frozen on the status bar until the next key press.
    #[test]
    fn spinner_returning_to_idle_makes_poll_cycle_dirty() {
        let (mut app, _spawner) = app_with_manual_spawner(StubEngine::with_threads(&["main"]));
        app.poll_cycle(); // prime the engine status key
        app.spinner.force_state(SpinnerState::Resolving);
        app.spinner.expire_min_display();
        assert!(app.poll_cycle(), "Resolving → Idle must request a redraw");
        assert_eq!(app.spinner.state(), SpinnerState::Idle);
        assert!(!app.poll_cycle(), "then rest is silent again");
    }

    /// The debounced preview rebuild fires on a tick with NO input: without
    /// `maybe_refresh_preview`'s `true` the stack preview would keep showing
    /// the previously selected thread until the next key press.
    #[test]
    fn debounced_preview_refresh_makes_poll_cycle_dirty() {
        let (mut app, _spawner) = app_with_manual_spawner(StubEngine::with_threads(&["a", "b"]));
        app.poll_cycle(); // prime the engine status key
        app.handle_input(InputEvent::Down); // marks the preview dirty
        app.preview_dirty_since = Some(Instant::now() - Duration::from_secs(1));
        assert!(
            app.poll_cycle(),
            "the debounced preview rebuild must repaint"
        );
        assert!(!app.poll_cycle(), "then rest is silent again");
    }

    /// A landed collection page is a mutation of `stack_state`: without
    /// `poll_pages`'s `true` the freshly loaded entries would not appear until
    /// the user pressed another key.
    #[test]
    fn landed_collection_page_makes_poll_cycle_dirty() {
        let mut frame = make_frame(10);
        frame.has_variables = true;
        let vars = vec![VariableInfo {
            index: 0,
            value: FieldValue::ObjectRef {
                id: WALKED_CID,
                class_name: "Object[]".to_string(),
                entry_count: Some(250),
                inline_value: None,
            },
        }];
        let engine =
            StubEngine::with_threads_and_frames(&["main"], vec![frame]).with_vars(10, vars);
        let (mut app, spawner) = app_with_manual_spawner(engine);
        app.handle_input(InputEvent::Enter); // → StackFrames
        app.handle_input(InputEvent::Enter); // expand frame 10
        app.handle_input(InputEvent::Down); // → OnVar{0,0} (collection)
        app.handle_input(InputEvent::Enter); // open collection: enqueues page 0
        app.poll_cycle(); // prime the engine status key; page still in flight
        spawner.release_all();
        assert!(app.poll_cycle(), "a landed collection page must repaint");
    }
}
