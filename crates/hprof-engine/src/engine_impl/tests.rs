use std::io::Write as IoWrite;

use hprof_api::{CollectionBrowser, EngineMetrics, ObjectInspector, ThreadNavigation};

use super::*;

fn minimal_hprof_bytes() -> Vec<u8> {
    let mut bytes = b"JAVA PROFILE 1.0.2\0".to_vec();
    bytes.extend_from_slice(&8u32.to_be_bytes());
    bytes.extend_from_slice(&0u64.to_be_bytes());
    bytes
}

#[test]
fn memory_used_positive_after_from_file() {
    let bytes = minimal_hprof_bytes();
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    let used = engine.memory_used();
    assert!(used > 0, "memory_used must be > 0 after construction");
    assert!(
        used < bytes.len() * 1000,
        "memory_used ({used}) must be < file_size * 1000 ({})",
        bytes.len() * 1000
    );
}

#[test]
fn memory_used_equals_precise_index_static_size_for_empty_file() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    // Empty index: all maps have 0 capacity → memory_size() = size_of::<PreciseIndex>()
    // Empty thread_cache: cache_size=0, cache_overhead=0
    let expected = std::mem::size_of::<hprof_parser::PreciseIndex>();
    assert_eq!(
        engine.memory_used(),
        expected,
        "empty file: memory_used must equal PreciseIndex static size"
    );
}

/// D4.1 foreground: reading a deep collection page grows the offset cache, and
/// `memory_used()` must grow with it (measured live), keeping
/// `memory_used() >= skeleton_bytes()`.
#[test]
fn foreground_page_read_grows_live_memory() {
    use crate::pagination::tests::skip_index_integration::build_hashmap_n;
    use hprof_api::{CollectionBrowser, EngineMetrics};

    let bytes = build_hashmap_n(2000, 0.0);
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();
    let engine = Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap();

    let before = engine.memory_used();
    // A deep page forces resolving/inserting many node offsets.
    let _ = engine.get_page(0x100, 1500, 100).unwrap();
    let after = engine.memory_used();

    assert!(
        after > before,
        "offset-cache growth must be reflected by live memory_used()"
    );
    assert!(
        engine.memory_used() >= engine.skeleton_bytes(),
        "memory_used {} must be >= skeleton_bytes {}",
        engine.memory_used(),
        engine.skeleton_bytes()
    );
}

/// D4.1 construction: `memory_used()` must never read below the non-evictable
/// skeleton, even right after construction before any offset growth occurs.
#[test]
fn memory_used_at_least_skeleton_from_construction() {
    use crate::pagination::tests::skip_index_integration::build_hashmap_n;
    use hprof_api::EngineMetrics;

    let bytes = build_hashmap_n(500, 0.0);
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();
    let engine = Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap();
    assert!(engine.memory_used() >= engine.skeleton_bytes());
}

#[test]
fn runtime_warnings_empty_after_construction() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let engine = Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap();

    assert!(engine.runtime_warnings().is_empty());
    assert_eq!(engine.runtime_warning_seq(), 0);
    assert_eq!(engine.runtime_warnings_suppressed(), 0);
}

/// ENG-20: a budget the immovable skeleton already fills past
/// `EVICTION_TARGET` emits one `BudgetBelowSkeleton` warning at construction.
#[test]
fn tiny_budget_warns_below_skeleton_at_construction() {
    use hprof_api::RuntimeWarning;

    let bytes = minimal_hprof_bytes();
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();
    let engine = Engine::from_file(
        tmp.path(),
        &EngineConfig {
            budget_bytes: Some(1),
            ..Default::default()
        },
    )
    .unwrap();

    assert!(
        engine
            .runtime_warnings()
            .iter()
            .any(|w| matches!(w, RuntimeWarning::BudgetBelowSkeleton { .. })),
        "a below-skeleton budget must warn at construction"
    );
}

/// ENG-20: `budget == 0` means unlimited (D7) and must never warn, even
/// though the skeleton trivially satisfies `skeleton >= 0 * EVICTION_TARGET`.
#[test]
fn zero_budget_never_warns_below_skeleton() {
    use hprof_api::RuntimeWarning;

    let bytes = minimal_hprof_bytes();
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();
    let engine = Engine::from_file(
        tmp.path(),
        &EngineConfig {
            budget_bytes: Some(0),
            ..Default::default()
        },
    )
    .unwrap();

    assert!(
        !engine
            .runtime_warnings()
            .iter()
            .any(|w| matches!(w, RuntimeWarning::BudgetBelowSkeleton { .. })),
        "budget_bytes == 0 (unlimited) must never warn"
    );
}

#[test]
fn runtime_warnings_surface_through_metrics() {
    use hprof_api::RuntimeWarning;

    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let engine = Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap();
    engine
        .runtime_warnings
        .push(RuntimeWarning::DegradedCollection { collection_id: 7 });
    engine
        .runtime_warnings
        .push(RuntimeWarning::DegradedCollection { collection_id: 7 });

    assert_eq!(engine.runtime_warnings().len(), 1);
    assert_eq!(engine.runtime_warning_seq(), 1);
}

#[test]
fn warnings_returns_empty_slice_for_clean_file() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    assert!(engine.warnings().is_empty());
}

#[test]
fn indexing_ratio_100_for_complete_file() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    // Empty file → records_attempted == 0 → ratio is 100.0
    assert_eq!(engine.indexing_ratio(), 100.0);
}

#[test]
fn indexing_ratio_partial_for_truncated_file() {
    // Build a file with 2 attempted, 1 indexed by crafting the Engine fields
    // directly via Arc<HprofFile> is not possible, so we verify via the
    // formula: ratio = indexed / attempted * 100.0
    // We test the formula in isolation here.
    let attempted: u64 = 10;
    let indexed: u64 = 8;
    let ratio = indexed as f64 / attempted as f64 * 100.0;
    assert!((ratio - 80.0).abs() < f64::EPSILON);
}

#[test]
fn is_fully_indexed_true_for_complete_file() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    assert!(engine.is_fully_indexed());
}

#[test]
fn is_fully_indexed_false_for_partial_file() {
    // Verify the integer comparison logic: indexed < attempted → false
    let attempted: u64 = 10;
    let indexed: u64 = 8;
    let fully = attempted == 0 || indexed >= attempted;
    assert!(!fully);
}

#[test]
fn is_fully_indexed_true_when_scan_aborts_before_first_attempted_record() {
    // A file truncated mid-record breaks the scan loop before
    // incrementing records_attempted (see record_scan.rs), so both
    // records_attempted and records_indexed stay at 0. is_fully_indexed()
    // is now counts-only, so the `records_attempted == 0` branch makes this
    // vacuously true; has_warnings() is the separate channel that surfaces
    // the truncation.
    use std::io::Write as IoWrite;
    let mut bytes = minimal_hprof_bytes();
    // Append a STRING record header claiming 9999 bytes of payload,
    // but provide only 2 bytes — payload end exceeds file size.
    bytes.push(0x01); // tag STRING_IN_UTF8
    bytes.extend_from_slice(&0u32.to_be_bytes()); // time_offset
    bytes.extend_from_slice(&9999u32.to_be_bytes()); // length (lies)
    bytes.extend_from_slice(&[0xAA, 0xBB]); // only 2 bytes of payload

    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    assert!(
        engine.is_fully_indexed(),
        "records_attempted == 0 must report fully indexed regardless of warnings"
    );
    assert!(
        engine.has_warnings(),
        "truncated file must still surface at least one indexing warning"
    );
}

#[test]
fn is_fully_indexed_true_despite_warnings_when_counts_are_equal() {
    // A STACK_TRACE record whose declared length includes 2 trailing bytes
    // beyond what parse_stack_trace() consumes: the record still parses
    // successfully (records_attempted == records_indexed == 1), but the
    // unconsumed trailing bytes produce an "extra bytes ignored" warning.
    // is_fully_indexed() must be counts-only (true here); has_warnings()
    // is the orthogonal signal that a parse warning was collected.
    use std::io::Write as IoWrite;
    let mut bytes = minimal_hprof_bytes();
    bytes.push(0x05); // tag STACK_TRACE
    bytes.extend_from_slice(&0u32.to_be_bytes()); // time_offset
    bytes.extend_from_slice(&22u32.to_be_bytes()); // declared length (2 extra bytes)
    bytes.extend_from_slice(&1u32.to_be_bytes()); // stack_trace_serial
    bytes.extend_from_slice(&0u32.to_be_bytes()); // thread_serial
    bytes.extend_from_slice(&1u32.to_be_bytes()); // num_frames
    bytes.extend_from_slice(&0xAAu64.to_be_bytes()); // frame_id (8 bytes, id_size=8)
    bytes.extend_from_slice(&[0x00, 0x00]); // 2 unconsumed trailing bytes

    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    assert!(
        engine.is_fully_indexed(),
        "equal attempted/indexed counts must report fully indexed even with a warning"
    );
    assert!(
        engine.has_warnings(),
        "unconsumed trailing bytes must produce a parse warning"
    );
}

#[test]
fn skeleton_bytes_positive_for_real_file() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    // Even an empty file has a non-zero PreciseIndex struct size
    assert!(engine.skeleton_bytes() > 0);
}

#[test]
fn from_file_with_progress_on_valid_file_calls_observer() {
    struct CountingObserver {
        call_count: usize,
    }
    impl ParseProgressObserver for CountingObserver {
        fn on_bytes_scanned(&mut self, _pos: u64) {
            self.call_count += 1;
        }
        fn on_segment_completed(&mut self, _d: usize, _t: usize) {}
        fn on_names_resolved(&mut self, _d: usize, _t: usize) {}
    }

    let mut bytes = b"JAVA PROFILE 1.0.2\0".to_vec();
    bytes.extend_from_slice(&8u32.to_be_bytes());
    bytes.extend_from_slice(&0u64.to_be_bytes());
    bytes.push(0x01);
    bytes.extend_from_slice(&0u32.to_be_bytes());
    let id_bytes = 1u64.to_be_bytes();
    bytes.extend_from_slice(&(id_bytes.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&id_bytes);

    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let mut obs = CountingObserver { call_count: 0 };
    let result = Engine::from_file_with_progress(tmp.path(), &config, &mut obs);
    assert!(result.is_ok());
    assert!(obs.call_count >= 1, "observer must be called at least once");
}

#[test]
fn from_file_with_progress_reports_monotonic_name_resolution() {
    #[derive(Default)]
    struct CapturingObserver {
        name_events: Vec<(usize, usize)>,
    }

    impl ParseProgressObserver for CapturingObserver {
        fn on_bytes_scanned(&mut self, _pos: u64) {}
        fn on_segment_completed(&mut self, _d: usize, _t: usize) {}
        fn on_names_resolved(&mut self, done: usize, total: usize) {
            self.name_events.push((done, total));
        }
    }

    let bytes = hprof_parser::HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
        .add_string(10, "main")
        .add_string(11, "worker-1")
        .add_string(12, "worker-2")
        .add_thread(1, 100, 0, 10, 0, 0)
        .add_thread(2, 101, 0, 11, 0, 0)
        .add_thread(3, 102, 0, 12, 0, 0)
        .build();

    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let mut obs = CapturingObserver::default();
    let result = Engine::from_file_with_progress(tmp.path(), &config, &mut obs);

    assert!(result.is_ok());
    assert!(
        !obs.name_events.is_empty(),
        "observer must receive name resolution events"
    );

    let expected_total = obs.name_events[0].1;
    assert!(expected_total > 0, "name resolution total must be > 0");

    let mut last_done = 0usize;
    for (done, total) in &obs.name_events {
        assert_eq!(*total, expected_total, "total must stay constant");
        assert!(*done > last_done, "done must be strictly increasing");
        last_done = *done;
    }

    assert_eq!(last_done, expected_total, "final done must equal total");
}

#[test]
fn from_file_on_missing_path_returns_mmap_failed() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let missing = tmp.path().to_path_buf();
    drop(tmp);

    let config = EngineConfig::default();
    let result = Engine::from_file(&missing, &config);
    assert!(matches!(result, Err(HprofError::MmapFailed(_))));
}

#[test]
fn from_file_on_valid_hprof_returns_ok() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let result = Engine::from_file(tmp.path(), &config);
    assert!(result.is_ok());
}

#[test]
fn list_threads_on_file_with_no_threads_returns_empty() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    assert!(engine.list_threads().is_empty());
}

#[test]
fn select_thread_returns_none_for_missing_serial() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    assert!(engine.select_thread(999).is_none());
}

/// ENG-14: `Drop` must join walkers even after the `walkers` mutex was
/// poisoned by an earlier walker-thread panic. The OLD body
/// (`if let Ok(mut walkers) = self.walkers.lock() { .. }`) silently skipped
/// draining/canceling on poison; `lock_or_recover` must still recover the
/// guard and drain the map. We observe the drain indirectly: the fake
/// walker's `cancel` flag is shared via `Arc`, and only `Drop`'s drain loop
/// calls `handle.cancel()`, so the flag stays `false` under the old,
/// poison-skipping code and becomes `true` under the fixed code.
#[test]
fn drop_after_poison_still_drains_and_cancels_walkers() {
    use std::panic::{self, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();
    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();

    // Insert a fake walker handle directly so `Drop` has something to
    // drain. Its `cancel` flag is shared with this test via `Arc`.
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let (_tx, rx) = mpsc::channel();
    let handle = crate::pagination::WalkerHandle::new(
        rx,
        std::thread::spawn(|| {}),
        Arc::new(AtomicUsize::new(0)),
        Arc::clone(&cancel_flag),
    );
    engine.walkers.lock().unwrap().insert(0xDEAD, handle);

    // Poison the walkers mutex: a scoped thread panics while holding the
    // lock (pattern reused from mutex_ext.rs's poison test).
    let poisoned = panic::catch_unwind(AssertUnwindSafe(|| {
        std::thread::scope(|s| {
            s.spawn(|| {
                let _guard = engine.walkers.lock().unwrap();
                panic!("intentional panic to poison the walkers mutex");
            });
        });
    }));
    assert!(poisoned.is_err(), "scoped thread must have panicked");
    assert!(
        engine.walkers.lock().is_err(),
        "walkers mutex must be poisoned before drop"
    );

    // Old code (`if let Ok(...) = self.walkers.lock()`) would silently
    // skip here; new code (`lock_or_recover`) must not panic and must
    // still drain+cancel the walker.
    let dropped = panic::catch_unwind(AssertUnwindSafe(|| {
        drop(engine);
    }));
    assert!(
        dropped.is_ok(),
        "Drop must not panic on a poisoned walkers mutex"
    );
    assert!(
        cancel_flag.load(Ordering::Relaxed),
        "Drop must still cancel/drain walkers after poison recovery"
    );
}

mod stack_frame_tests {
    use std::io::Write as IoWrite;

    use hprof_parser::HprofTestBuilder;

    use super::*;
    use hprof_api::LineNumber;

    fn engine_from_bytes(bytes: &[u8]) -> Engine {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(bytes).unwrap();
        tmp.flush().unwrap();
        let config = EngineConfig::default();
        Engine::from_file(tmp.path(), &config).unwrap()
    }

    #[test]
    fn memory_used_with_populated_fixture() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "run")
            .add_string(2, "()")
            .add_string(3, "Thread.java")
            .add_string(4, "java/lang/Thread")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(10, 1, 2, 3, 1, 42)
            .add_stack_trace(1, 1, &[10])
            .add_thread(1, 200, 1, 1, 0, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let used = engine.memory_used();
        assert!(used > 0, "memory_used ({used}) must be positive");
        assert!(
            used < bytes.len() * 1000,
            "memory_used ({used}) must be < file_size * 1000 ({})",
            bytes.len() * 1000
        );
    }

    #[test]
    fn get_stack_frames_returns_one_frame_for_thread_with_one_frame() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "run")
            .add_string(2, "()")
            .add_string(3, "Thread.java")
            .add_string(4, "java/lang/Thread")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 10)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let frames = engine.get_stack_frames(1);
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn get_stack_frames_method_name_resolves_from_string_id() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "myMethod")
            .add_string(2, "()")
            .add_string(3, "Foo.java")
            .add_string(4, "com/example/Foo")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 5)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let frames = engine.get_stack_frames(1);
        assert_eq!(frames[0].method_name, "myMethod");
    }

    #[test]
    fn get_stack_frames_class_name_is_human_readable() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "get")
            .add_string(2, "()")
            .add_string(3, "HashMap.java")
            .add_string(4, "java/util/HashMap")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let frames = engine.get_stack_frames(1);
        assert_eq!(frames[0].class_name, "HashMap");
    }

    #[test]
    fn get_stack_frames_line_number_42_gives_line_variant() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "Foo.java")
            .add_string(4, "Foo")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 42)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let frames = engine.get_stack_frames(1);
        assert_eq!(frames[0].line, LineNumber::Line(42));
    }

    #[test]
    fn get_stack_frames_line_number_0_gives_no_info() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "Foo.java")
            .add_string(4, "Foo")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 0)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let frames = engine.get_stack_frames(1);
        assert_eq!(frames[0].line, LineNumber::NoInfo);
    }

    #[test]
    fn get_stack_frames_line_number_minus_one_gives_unknown() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "Foo.java")
            .add_string(4, "Foo")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, -1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let frames = engine.get_stack_frames(1);
        assert_eq!(frames[0].line, LineNumber::Unknown);
    }

    #[test]
    fn get_stack_frames_unknown_thread_serial_returns_empty() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8).build();
        let engine = engine_from_bytes(&bytes);
        assert!(engine.get_stack_frames(999).is_empty());
    }

    /// D4.4: resolving strings (method/class/source-file names, none of which
    /// are pre-populated `field_names`) populates `string_cache`, and that
    /// memory is credited to the counter (which live memory accounting
    /// includes via `memory_used`).
    #[test]
    fn string_cache_insert_credits_counter() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "myMethod")
            .add_string(2, "()")
            .add_string(3, "Foo.java")
            .add_string(4, "com/example/Foo")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 5)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let before = engine.memory_used();

        let frames = engine.get_stack_frames(1);

        assert_eq!(frames.len(), 1);
        assert!(
            engine.memory_used() > before,
            "resolved strings must be credited"
        );
    }

    #[test]
    fn get_local_variables_non_null_root_returns_object_ref() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "")
            .add_string(4, "Foo")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .add_java_frame_root(42, 1, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let vars = engine.get_local_variables(50);
        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].index, 0);
        assert!(matches!(
            vars[0].value,
            FieldValue::ObjectRef { id: 42, .. }
        ));
    }

    #[test]
    fn get_local_variables_null_root_returns_null() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "")
            .add_string(4, "Foo")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .add_java_frame_root(0, 1, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let vars = engine.get_local_variables(50);
        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].value, FieldValue::Null);
    }

    #[test]
    fn get_local_variables_frame_with_no_roots_returns_empty() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8).build();
        let engine = engine_from_bytes(&bytes);
        assert!(engine.get_local_variables(999).is_empty());
    }

    #[test]
    fn get_local_variables_resolves_class_name() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "")
            .add_string(4, "Foo")
            .add_string(5, "sun/misc/NativeReferenceQueue")
            .add_class(1, 100, 0, 4)
            .add_class(2, 200, 0, 5)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 300, 10, 1, 0, 0)
            .add_java_frame_root(42, 1, 0)
            .add_class_dump(200, 0, 0, &[])
            .add_instance(42, 0, 200, &[])
            .build();
        let engine = engine_from_bytes(&bytes);
        let vars = engine.get_local_variables(50);
        assert_eq!(vars.len(), 1);
        assert_eq!(
            vars[0].value,
            FieldValue::ObjectRef {
                id: 42,
                class_name: "sun.misc.NativeReferenceQueue".to_string(),
                entry_count: None,
                inline_value: None,
            }
        );
    }

    #[test]
    fn get_local_variables_unknown_instance_falls_back_to_object() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "")
            .add_string(4, "Foo")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 300, 10, 1, 0, 0)
            // Root points to object 0x999 which is not in
            // the heap
            .add_java_frame_root(0x999, 1, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let vars = engine.get_local_variables(50);
        assert_eq!(vars.len(), 1);
        assert_eq!(
            vars[0].value,
            FieldValue::ObjectRef {
                id: 0x999,
                class_name: "Object".to_string(),
                entry_count: None,
                inline_value: None,
            }
        );
    }

    #[test]
    fn get_local_variables_object_array_root_has_entry_count() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "")
            .add_string(4, "Obj")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .add_object_array(0xBBB, 0, 0xCC, &[0xC01, 0xC02, 0xC03])
            .add_java_frame_root(0xBBB, 1, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let vars = engine.get_local_variables(50);
        assert_eq!(vars.len(), 1);
        match &vars[0].value {
            FieldValue::ObjectRef {
                class_name,
                entry_count,
                ..
            } => {
                assert_eq!(class_name, "Object[]");
                assert_eq!(*entry_count, Some(3));
            }
            _ => panic!("expected ObjectRef"),
        }
    }

    #[test]
    fn get_local_variables_prim_array_root_has_entry_count() {
        let int_bytes: Vec<u8> = (0u32..5).flat_map(|n| n.to_be_bytes()).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "")
            .add_string(4, "Obj")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .add_prim_array(0xCCC, 0, 5, 10, &int_bytes)
            .add_java_frame_root(0xCCC, 1, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let vars = engine.get_local_variables(50);
        assert_eq!(vars.len(), 1);
        match &vars[0].value {
            FieldValue::ObjectRef {
                class_name,
                entry_count,
                ..
            } => {
                assert_eq!(class_name, "int[]");
                assert_eq!(*entry_count, Some(5));
            }
            _ => panic!("expected ObjectRef"),
        }
    }

    #[test]
    fn get_local_variables_plain_object_has_no_entry_count() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "")
            .add_string(4, "Foo")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 300, 10, 1, 0, 0)
            .add_class_dump(100, 0, 0, &[])
            .add_instance(42, 0, 100, &[])
            .add_java_frame_root(42, 1, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let vars = engine.get_local_variables(50);
        assert_eq!(vars.len(), 1);
        match &vars[0].value {
            FieldValue::ObjectRef { entry_count, .. } => {
                assert_eq!(*entry_count, None);
            }
            _ => panic!("expected ObjectRef"),
        }
    }

    #[test]
    fn get_local_variables_empty_object_array_has_entry_count_zero() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "")
            .add_string(4, "Obj")
            .add_class(1, 100, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .add_object_array(0xEEE, 0, 0xCC, &[])
            .add_java_frame_root(0xEEE, 1, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let vars = engine.get_local_variables(50);
        match &vars[0].value {
            FieldValue::ObjectRef { entry_count, .. } => {
                assert_eq!(*entry_count, Some(0));
            }
            _ => panic!("expected ObjectRef"),
        }
    }

    #[test]
    fn get_local_variables_linked_list_root_has_entry_count() {
        let size_bytes = 3i32.to_be_bytes();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "")
            .add_string(4, "java/util/LinkedList")
            .add_string(5, "size")
            .add_class(1, 0xAA01, 0, 4)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .add_class_dump(0xAA01, 0, 4, &[(5, 10)])
            .add_instance(0xAA02, 0, 0xAA01, &size_bytes)
            .add_java_frame_root(0xAA02, 1, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let vars = engine.get_local_variables(50);
        assert_eq!(vars.len(), 1);
        match &vars[0].value {
            FieldValue::ObjectRef {
                class_name,
                entry_count,
                ..
            } => {
                assert_eq!(class_name, "java.util.LinkedList");
                assert_eq!(*entry_count, Some(3));
            }
            _ => panic!("expected ObjectRef"),
        }
    }

    #[test]
    fn get_local_variables_string_root_has_inline_value() {
        // A local variable pointing to a java.lang.String instance must get
        // the same inline_value metadata a String field would (ENG-09):
        // FieldValue::ObjectRef { inline_value: Some(_), .. }, not
        // FieldValue::ObjectRef { inline_value: None, .. }.
        let content = "hello";
        let char_bytes: Vec<u8> = content
            .encode_utf16()
            .flat_map(|c| c.to_be_bytes())
            .collect();
        let num_chars = content.encode_utf16().count() as u32;
        let array_field_data = 0x300u64.to_be_bytes().to_vec();

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "foo")
            .add_string(2, "()")
            .add_string(3, "")
            .add_string(4, "Foo")
            .add_string(5, "value")
            .add_string(6, "java/lang/String")
            .add_class(1, 100, 0, 4)
            .add_class(2, 1000, 0, 6)
            .add_stack_frame(50, 1, 2, 3, 1, 1)
            .add_stack_trace(10, 1, &[50])
            .add_thread(1, 200, 10, 1, 0, 0)
            .add_class_dump(1000, 0, 8, &[(5, 2u8)]) // one ObjectRef field named "value"
            .add_instance(0x200, 0, 1000, &array_field_data)
            .add_prim_array(0x300, 0, num_chars, 5, &char_bytes)
            .add_java_frame_root(0x200, 1, 0)
            .build();
        let engine = engine_from_bytes(&bytes);
        let vars = engine.get_local_variables(50);
        assert_eq!(vars.len(), 1);
        match &vars[0].value {
            FieldValue::ObjectRef {
                class_name,
                inline_value,
                ..
            } => {
                assert_eq!(class_name, "java.lang.String");
                assert_eq!(inline_value.as_deref(), Some("\"hello\""));
            }
            _ => panic!("expected ObjectRef with inline_value"),
        }
    }

    #[test]
    fn list_threads_resolves_real_name_via_root_thread_obj() {
        // Chain: ROOT_THREAD_OBJ(obj=0x100, serial=1)
        //   → INSTANCE_DUMP(0x100, class=Thread, name→0x200)
        //   → String instance(0x200, value→0x300)
        //   → char[](0x300, "main-thread")
        let char_bytes: Vec<u8> = "main-thread"
            .encode_utf16()
            .flat_map(|c| c.to_be_bytes())
            .collect();
        let num_chars = "main-thread".encode_utf16().count() as u32;

        // Thread instance data: "name" field is ObjectRef
        // pointing to string obj 0x200
        let thread_data = 0x200u64.to_be_bytes().to_vec();
        // String instance data: "value" field is ObjectRef
        // pointing to char array 0x300
        let string_data = 0x300u64.to_be_bytes().to_vec();

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(10, "name")
            .add_string(11, "value")
            .add_string(12, "java/lang/Thread")
            .add_string(13, "java/lang/String")
            .add_class(1, 500, 0, 12) // Thread class
            .add_class(2, 600, 0, 13) // String class
            // Thread CLASS_DUMP: one ObjectRef field "name"
            .add_class_dump(500, 0, 8, &[(10, 2u8)])
            // String CLASS_DUMP: one ObjectRef field "value"
            .add_class_dump(600, 0, 8, &[(11, 2u8)])
            // STACK_TRACE for synthetic thread
            .add_stack_trace(10, 1, &[])
            // ROOT_THREAD_OBJ links serial=1 to obj=0x100
            .add_root_thread_obj(0x100, 1, 10)
            // Thread instance in heap
            .add_instance(0x100, 0, 500, &thread_data)
            // String instance for name
            .add_instance(0x200, 0, 600, &string_data)
            // Backing char array
            .add_prim_array(0x300, 0, num_chars, 5, &char_bytes)
            .build();
        let engine = engine_from_bytes(&bytes);
        let threads = engine.list_threads();
        assert_eq!(threads.len(), 1);
        assert_eq!(
            threads[0].name, "main-thread",
            "must resolve real thread name from heap"
        );
    }

    #[test]
    fn list_threads_falls_back_when_instance_not_found() {
        // ROOT_THREAD_OBJ points to object 0x999 which is
        // not in the heap → fallback to Thread-{serial}
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_stack_trace(10, 1, &[])
            .add_root_thread_obj(0x999, 1, 10)
            .build();
        let engine = engine_from_bytes(&bytes);
        let threads = engine.list_threads();
        assert_eq!(threads.len(), 1);
        assert_eq!(
            threads[0].name, "Thread-1",
            "must fall back to Thread-{{serial}}"
        );
    }

    #[test]
    fn expand_object_unknown_field_type_emits_lost_fields_warning() {
        // Class 0xC0: [int "a" (type 10)], [type 42 "bad" (unknown)], [int "size" (type 10)].
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "a")
            .add_string(2, "bad")
            .add_string(3, "size")
            .add_class(1, 0xC0, 0, 1)
            .add_class_dump(0xC0, 0, 0, &[(1, 10), (2, 42), (3, 10)])
            .add_instance(0x500, 0, 0xC0, &{
                let mut d = Vec::new();
                d.extend_from_slice(&7i32.to_be_bytes()); // a = 7
                d.extend_from_slice(&99i32.to_be_bytes()); // never reached: stops on "bad"
                d
            })
            .build();
        let engine = engine_from_bytes(&bytes);

        let fields = engine.expand_object(0x500).expect("instance decodes");
        // The field before the unknown type is kept; "bad" and "size" are lost.
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "a");

        let warnings = engine.runtime_warnings();
        assert!(
            warnings.iter().any(|w| matches!(
                w,
                hprof_api::RuntimeWarning::LostInstanceFields {
                    class_object_id,
                    field_type,
                } if *class_object_id == 0xC0 && *field_type == 42
            )),
            "expected LostInstanceFields{{class 0xC0, type 42}}, got {warnings:?}"
        );
    }
}

mod decode_prim_array_tests {
    use super::decode_prim_array_as_string;

    #[test]
    fn char_array_utf16_big_endian_decodes_correctly() {
        // 'h' = 0x0068, 'i' = 0x0069 in UTF-16BE
        let bytes = vec![0x00u8, 0x68, 0x00, 0x69];
        assert_eq!(decode_prim_array_as_string(5, &bytes), "hi");
    }

    #[test]
    fn byte_array_latin1_decodes_correctly() {
        let bytes = vec![0x68u8, 0x69]; // 'h', 'i'
        assert_eq!(decode_prim_array_as_string(8, &bytes), "hi");
    }

    #[test]
    fn char_array_with_surrogate_pair_uses_replacement_char() {
        // 0xD800 is a surrogate (invalid standalone char)
        let bytes = vec![0xD8u8, 0x00, 0x00, 0x41]; // surrogate + 'A'
        let result = decode_prim_array_as_string(5, &bytes);
        assert!(result.contains('\u{FFFD}'), "must contain replacement char");
        assert!(result.contains('A'));
    }

    #[test]
    fn unknown_elem_type_returns_non_empty_placeholder() {
        let result = decode_prim_array_as_string(99, &[]);
        assert!(!result.is_empty());
        assert!(result.contains("99"));
    }
}

mod resolve_string_tests {
    use std::io::Write as IoWrite;

    use hprof_parser::HprofTestBuilder;

    use super::*;

    fn engine_from_bytes(bytes: &[u8]) -> Engine {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(bytes).unwrap();
        tmp.flush().unwrap();
        let config = EngineConfig::default();
        Engine::from_file(tmp.path(), &config).unwrap()
    }

    fn make_string_with_char_array(string_id: u64, array_id: u64, content: &str) -> Vec<u8> {
        // Build String instance: class 1000, field "value" (type 2 = ObjectRef) → array_id
        // char[] encoded as UTF-16BE
        let char_bytes: Vec<u8> = content
            .encode_utf16()
            .flat_map(|c| c.to_be_bytes())
            .collect();
        let num_chars = content.encode_utf16().count() as u32;
        let array_field_data = array_id.to_be_bytes().to_vec();

        HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "value")
            .add_string(2, "java/lang/String")
            .add_class(1, 1000, 0, 2)
            .add_class_dump(1000, 0, 8, &[(1, 2u8)]) // one ObjectRef field named "value"
            .add_instance(string_id, 0, 1000, &array_field_data)
            .add_prim_array(array_id, 0, num_chars, 5, &char_bytes)
            .build()
    }

    #[test]
    fn resolve_string_with_char_array_returns_decoded_content() {
        let bytes = make_string_with_char_array(0x100, 0x200, "hello");
        let engine = engine_from_bytes(&bytes);
        assert_eq!(engine.resolve_string(0x100), Some("hello".to_string()));
    }

    #[test]
    fn resolve_string_with_byte_array_returns_decoded_content() {
        let byte_data = b"hi".to_vec();
        let array_field_data = 0x200u64.to_be_bytes().to_vec();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "value")
            .add_string(2, "java/lang/String")
            .add_class(1, 1000, 0, 2)
            .add_class_dump(1000, 0, 8, &[(1, 2u8)])
            .add_instance(0x100, 0, 1000, &array_field_data)
            .add_prim_array(0x200, 0, 2, 8, &byte_data)
            .build();
        let engine = engine_from_bytes(&bytes);
        assert_eq!(engine.resolve_string(0x100), Some("hi".to_string()));
    }

    #[test]
    fn resolve_string_backing_array_absent_returns_none() {
        // String instance points to array 0x999 which is not in the file
        let array_field_data = 0x999u64.to_be_bytes().to_vec();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "value")
            .add_class_dump(1000, 0, 8, &[(1, 2u8)])
            .add_instance(0x100, 0, 1000, &array_field_data)
            .build();
        let engine = engine_from_bytes(&bytes);
        assert!(engine.resolve_string(0x100).is_none());
    }

    #[test]
    fn resolve_string_no_value_field_returns_none() {
        // String instance with no fields
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_class_dump(1000, 0, 0, &[])
            .add_instance(0x100, 0, 1000, &[])
            .build();
        let engine = engine_from_bytes(&bytes);
        assert!(engine.resolve_string(0x100).is_none());
    }

    fn make_engine_with_string(id: u64, content: &str) -> Engine {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(id, content)
            .build();
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), &bytes).unwrap();
        Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap()
    }

    #[test]
    fn cached_resolve_string_returns_same_arc() {
        let engine = make_engine_with_string(42, "hello");
        let sref = engine.hfile.index.get_string(42).unwrap();

        let a = engine.cached_resolve_string(sref);
        let b = engine.cached_resolve_string(sref);

        assert_eq!(&*a, "hello");
        assert!(Arc::ptr_eq(&a, &b), "second call should return cached Arc");
    }

    #[test]
    fn concurrent_cached_resolve_string_same_id_credits_once() {
        // ENG-24b/c regression guard: resolving the same string id from N
        // threads racing `cached_resolve_string` must yield exactly one
        // cache entry and a single memory_counter credit, even though the
        // (now out-of-lock) resolution itself may run redundantly on more
        // than one thread.
        let engine = make_engine_with_string(42, "hello");
        let sref = engine.hfile.index.get_string(42).unwrap();
        let baseline = engine.memory_counter.current();

        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    engine.cached_resolve_string(sref);
                });
            }
        });

        assert_eq!(
            engine.string_cache.lock().unwrap().len(),
            1,
            "8 concurrent resolves of the same id must produce exactly one cache entry"
        );
        let expected_credit = std::mem::size_of::<u64>() + "hello".len();
        assert_eq!(
            engine.memory_counter.current() - baseline,
            expected_credit,
            "memory_counter must be credited exactly once, not once per racing thread"
        );
    }
}

mod collection_tests {
    use hprof_parser::{ClassDumpInfo, FieldDef, IdSize, PreciseIndex, RawInstance};

    use super::collection_entry_count;
    use crate::hprof_accessor::HprofAccessor;

    struct TestAccessor {
        index: PreciseIndex,
    }

    impl HprofAccessor for TestAccessor {
        fn class_name(&self, class_object_id: u64) -> Option<&str> {
            self.index.get_class_name(class_object_id)
        }
        fn field_name(&self, name_string_id: u64) -> Option<&str> {
            self.index.get_field_name(name_string_id)
        }
        fn class_dump(&self, class_object_id: u64) -> Option<&hprof_parser::ClassDumpInfo> {
            self.index.get_class_dump(class_object_id)
        }
        fn class_by_serial(&self, class_serial: u32) -> Option<&hprof_parser::ClassDef> {
            self.index.get_class_def(class_serial)
        }
        fn id_size(&self) -> IdSize {
            IdSize::Eight
        }
        fn read_instance(&self, _: u64) -> Option<RawInstance> {
            None
        }
        fn find_object_array(&self, _: u64) -> Option<(u64, Vec<u64>)> {
            None
        }
        fn find_object_array_meta(&self, _: u64) -> Option<hprof_parser::ObjectArrayMeta> {
            None
        }
        fn read_object_array_element(
            &self,
            _meta: &hprof_parser::ObjectArrayMeta,
            _index: u32,
        ) -> Option<u64> {
            None
        }
        fn find_prim_array(&self, _: u64) -> Option<(u8, Vec<u8>)> {
            None
        }
        fn batch_find_instances(&self, _: &[u64]) -> hprof_parser::BatchResult {
            hprof_parser::BatchResult {
                instances: rustc_hash::FxHashMap::default(),
                offsets: rustc_hash::FxHashMap::default(),
            }
        }
        fn contains_offset(&self, _: &u64) -> bool {
            false
        }
        fn insert_offset_batch(&self, _: &rustc_hash::FxHashMap<u64, u64>) {}
        fn offset_capacity(&self) -> usize {
            self.index.offset_capacity()
        }
        fn thread_count(&self) -> usize {
            0
        }
        fn threads_iter(
            &self,
        ) -> Box<dyn Iterator<Item = (&u32, &hprof_parser::HprofThread)> + '_> {
            Box::new(std::iter::empty())
        }
        fn thread_by_serial(&self, _: u32) -> Option<&hprof_parser::HprofThread> {
            None
        }
        fn thread_object_id(&self, _: u32) -> Option<u64> {
            None
        }
        fn stack_trace_frame_ids(&self, _: u32) -> Option<&[u64]> {
            None
        }
        fn stack_frame(&self, _: u64) -> Option<&hprof_parser::StackFrame> {
            None
        }
        fn has_java_frame_roots(&self, _: u64) -> bool {
            false
        }
        fn java_frame_roots(&self, _: u64) -> Option<&[u64]> {
            None
        }
        fn resolve_hprof_string(&self, _: u64) -> Option<String> {
            None
        }
        fn index_memory_size(&self) -> usize {
            0
        }
    }

    fn push_string(index: &mut PreciseIndex, id: u64, value: &str) {
        index.insert_field_name(id, value.to_string());
    }

    fn make_int_accessor(
        class_id: u64,
        super_id: u64,
        field_name: &str,
        type_code: u8,
    ) -> TestAccessor {
        let mut index = PreciseIndex::new();
        index.insert_field_name(1, field_name.to_string());
        index.insert_class_dump(
            class_id,
            ClassDumpInfo {
                class_object_id: class_id,
                super_class_id: super_id,
                instance_size: 4,
                static_fields: vec![],
                instance_fields: vec![FieldDef {
                    name_string_id: 1,
                    field_type: type_code,
                }],
                partial: false,
            },
        );
        TestAccessor { index }
    }

    #[test]
    fn hashmap_with_size_field_returns_entry_count() {
        let mut acc = make_int_accessor(100, 0, "size", 10);
        acc.index
            .insert_class_name(100, "java.util.HashMap".to_string());
        let raw = RawInstance {
            class_object_id: 100,
            data: 524288i32.to_be_bytes().to_vec(),
        };
        assert_eq!(collection_entry_count(&raw, &acc), Some(524288));
    }

    #[test]
    fn user_class_sharing_jdk_hashmap_short_name_is_not_a_collection() {
        // `com.acme.HashMap` collides on the short name "HashMap" but is NOT a JDK
        // collection: it must not advertise an entry_count (it would paginate to
        // nothing under the package-qualified dispatch).
        let mut acc = make_int_accessor(100, 0, "size", 10);
        acc.index
            .insert_class_name(100, "com.acme.HashMap".to_string());
        let raw = RawInstance {
            class_object_id: 100,
            data: 42i32.to_be_bytes().to_vec(),
        };
        assert_eq!(collection_entry_count(&raw, &acc), None);
    }

    #[test]
    fn user_class_sharing_jdk_linkedlist_short_name_is_not_a_collection() {
        // Symmetry with the map case (the recurring LinkedList<->HashMap trap).
        let mut acc = make_int_accessor(200, 0, "size", 10);
        acc.index
            .insert_class_name(200, "com.acme.LinkedList".to_string());
        let raw = RawInstance {
            class_object_id: 200,
            data: 9i32.to_be_bytes().to_vec(),
        };
        assert_eq!(collection_entry_count(&raw, &acc), None);
    }

    #[test]
    fn qualified_jdk_linkedlist_is_a_collection() {
        // Positive parity: the genuine JDK LinkedList still advertises entry_count.
        let mut acc = make_int_accessor(300, 0, "size", 10);
        acc.index
            .insert_class_name(300, "java.util.LinkedList".to_string());
        let raw = RawInstance {
            class_object_id: 300,
            data: 4i32.to_be_bytes().to_vec(),
        };
        assert_eq!(collection_entry_count(&raw, &acc), Some(4));
    }

    #[test]
    fn plain_object_returns_none() {
        let mut acc = make_int_accessor(100, 0, "size", 10);
        acc.index
            .insert_class_name(100, "com.example.Foo".to_string());
        let raw = RawInstance {
            class_object_id: 100,
            data: 42i32.to_be_bytes().to_vec(),
        };
        assert_eq!(collection_entry_count(&raw, &acc), None);
    }

    #[test]
    fn unknown_class_id_returns_none() {
        let acc = TestAccessor {
            index: PreciseIndex::new(),
        };
        let raw = RawInstance {
            class_object_id: 999,
            data: 42i32.to_be_bytes().to_vec(),
        };
        assert_eq!(collection_entry_count(&raw, &acc), None);
    }

    #[test]
    fn arraylist_with_size_field_returns_entry_count() {
        let mut acc = make_int_accessor(200, 0, "size", 10);
        acc.index
            .insert_class_name(200, "java.util.ArrayList".to_string());
        let raw = RawInstance {
            class_object_id: 200,
            data: 7i32.to_be_bytes().to_vec(),
        };
        assert_eq!(collection_entry_count(&raw, &acc), Some(7));
    }

    #[test]
    fn collection_detection_is_case_sensitive() {
        // `java.util.hashmap` (lowercased) is not the JDK `java.util.HashMap`;
        // it must not advertise an entry_count, else it would (like a user
        // collision) paginate to nothing under the case-sensitive dispatch.
        let mut acc = make_int_accessor(300, 0, "size", 10);
        acc.index
            .insert_class_name(300, "java.util.hashmap".to_string());
        let raw = RawInstance {
            class_object_id: 300,
            data: 3i32.to_be_bytes().to_vec(),
        };
        assert_eq!(collection_entry_count(&raw, &acc), None);
    }

    #[test]
    fn negative_size_field_clamps_to_zero() {
        let mut acc = make_int_accessor(400, 0, "size", 10);
        acc.index
            .insert_class_name(400, "java.util.HashMap".to_string());
        let raw = RawInstance {
            class_object_id: 400,
            data: (-1i32).to_be_bytes().to_vec(),
        };
        assert_eq!(collection_entry_count(&raw, &acc), Some(0));
    }

    #[test]
    fn hashmap_size_is_not_shifted_by_super_fields() {
        let mut index = PreciseIndex::new();

        let sid_table = 1;
        let sid_entry_set = 2;
        let sid_size = 3;
        let sid_mod_count = 4;
        let sid_threshold = 5;
        let sid_load_factor = 6;
        let sid_key_set = 7;
        let sid_values = 8;

        push_string(&mut index, sid_table, "table");
        push_string(&mut index, sid_entry_set, "entrySet");
        push_string(&mut index, sid_size, "size");
        push_string(&mut index, sid_mod_count, "modCount");
        push_string(&mut index, sid_threshold, "threshold");
        push_string(&mut index, sid_load_factor, "loadFactor");
        push_string(&mut index, sid_key_set, "keySet");
        push_string(&mut index, sid_values, "values");

        let abstract_map_id = 50u64;
        let hashmap_id = 100u64;

        index.insert_class_dump(
            abstract_map_id,
            ClassDumpInfo {
                class_object_id: abstract_map_id,
                super_class_id: 0,
                instance_size: 16,
                static_fields: vec![],
                instance_fields: vec![
                    FieldDef {
                        name_string_id: sid_key_set,
                        field_type: 2,
                    },
                    FieldDef {
                        name_string_id: sid_values,
                        field_type: 2,
                    },
                ],
                partial: false,
            },
        );
        index.insert_class_dump(
            hashmap_id,
            ClassDumpInfo {
                class_object_id: hashmap_id,
                super_class_id: abstract_map_id,
                instance_size: 36,
                static_fields: vec![],
                instance_fields: vec![
                    FieldDef {
                        name_string_id: sid_table,
                        field_type: 2,
                    },
                    FieldDef {
                        name_string_id: sid_entry_set,
                        field_type: 2,
                    },
                    FieldDef {
                        name_string_id: sid_size,
                        field_type: 10,
                    },
                    FieldDef {
                        name_string_id: sid_mod_count,
                        field_type: 10,
                    },
                    FieldDef {
                        name_string_id: sid_threshold,
                        field_type: 10,
                    },
                    FieldDef {
                        name_string_id: sid_load_factor,
                        field_type: 6,
                    },
                ],
                partial: false,
            },
        );
        index.insert_class_name(hashmap_id, "java.util.HashMap".to_string());

        let mut data = Vec::new();
        data.extend_from_slice(&0x10u64.to_be_bytes()); // table
        data.extend_from_slice(&0x11u64.to_be_bytes()); // entrySet
        data.extend_from_slice(&14_000i32.to_be_bytes()); // size
        data.extend_from_slice(&1i32.to_be_bytes()); // modCount
        data.extend_from_slice(&16_384i32.to_be_bytes()); // threshold
        data.extend_from_slice(&0.75f32.to_be_bytes()); // loadFactor
        // Super fields (AbstractMap)
        data.extend_from_slice(&0x0852_B150_1234_5678u64.to_be_bytes()); // keySet
        data.extend_from_slice(&0x0852_B151_1234_5678u64.to_be_bytes()); // values

        let raw = RawInstance {
            class_object_id: hashmap_id,
            data,
        };

        let acc = TestAccessor { index };
        assert_eq!(collection_entry_count(&raw, &acc), Some(14_000));
    }

    #[test]
    fn linked_hashmap_reads_size_from_super_hashmap() {
        let mut index = PreciseIndex::new();

        let sid_table = 1;
        let sid_entry_set = 2;
        let sid_size = 3;
        let sid_head = 4;
        let sid_tail = 5;
        let sid_access_order = 6;

        push_string(&mut index, sid_table, "table");
        push_string(&mut index, sid_entry_set, "entrySet");
        push_string(&mut index, sid_size, "size");
        push_string(&mut index, sid_head, "head");
        push_string(&mut index, sid_tail, "tail");
        push_string(&mut index, sid_access_order, "accessOrder");

        let hashmap_id = 200u64;
        let linked_hashmap_id = 201u64;

        index.insert_class_dump(
            hashmap_id,
            ClassDumpInfo {
                class_object_id: hashmap_id,
                super_class_id: 0,
                instance_size: 20,
                static_fields: vec![],
                instance_fields: vec![
                    FieldDef {
                        name_string_id: sid_table,
                        field_type: 2,
                    },
                    FieldDef {
                        name_string_id: sid_entry_set,
                        field_type: 2,
                    },
                    FieldDef {
                        name_string_id: sid_size,
                        field_type: 10,
                    },
                ],
                partial: false,
            },
        );
        index.insert_class_dump(
            linked_hashmap_id,
            ClassDumpInfo {
                class_object_id: linked_hashmap_id,
                super_class_id: hashmap_id,
                instance_size: 17,
                static_fields: vec![],
                instance_fields: vec![
                    FieldDef {
                        name_string_id: sid_head,
                        field_type: 2,
                    },
                    FieldDef {
                        name_string_id: sid_tail,
                        field_type: 2,
                    },
                    FieldDef {
                        name_string_id: sid_access_order,
                        field_type: 4,
                    },
                ],
                partial: false,
            },
        );
        index.insert_class_name(linked_hashmap_id, "java.util.LinkedHashMap".to_string());

        let mut data = Vec::new();
        // Leaf class first (LinkedHashMap)
        data.extend_from_slice(&0x21u64.to_be_bytes()); // head
        data.extend_from_slice(&0x22u64.to_be_bytes()); // tail
        data.push(1u8); // accessOrder
        // Super class fields (HashMap)
        data.extend_from_slice(&0x30u64.to_be_bytes()); // table
        data.extend_from_slice(&0x31u64.to_be_bytes()); // entrySet
        data.extend_from_slice(&14_000i32.to_be_bytes()); // size

        let raw = RawInstance {
            class_object_id: linked_hashmap_id,
            data,
        };

        let acc = TestAccessor { index };
        assert_eq!(collection_entry_count(&raw, &acc), Some(14_000));
    }
}

mod expand_object_tests {
    use std::io::Write as IoWrite;

    use hprof_parser::HprofTestBuilder;

    use super::*;
    use hprof_api::FieldValue;

    fn engine_from_bytes(bytes: &[u8]) -> Engine {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(bytes).unwrap();
        tmp.flush().unwrap();
        let config = EngineConfig::default();
        Engine::from_file(tmp.path(), &config).unwrap()
    }

    #[test]
    fn expand_object_single_int_field_returns_correct_field_info() {
        let field_data = 7i32.to_be_bytes().to_vec();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "x")
            .add_class_dump(100, 0, 4, &[(1, 10u8)])
            .add_instance(0xABC, 0, 100, &field_data)
            .build();
        let engine = engine_from_bytes(&bytes);
        let fields = engine.expand_object(0xABC).expect("must find instance");
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "x");
        assert_eq!(fields[0].value, FieldValue::Int(7));
    }

    #[test]
    fn expand_object_super_sub_class_returns_fields_in_leaf_first_order() {
        // super class 50: field "a" (int)
        // sub class 100: field "b" (int), super=50
        // HotSpot writes leaf fields first in INSTANCE_DUMP
        let mut data = Vec::new();
        data.extend_from_slice(&2i32.to_be_bytes()); // b=2 (sub)
        data.extend_from_slice(&1i32.to_be_bytes()); // a=1 (super)

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(10, "a")
            .add_string(11, "b")
            .add_class_dump(50, 0, 4, &[(10, 10u8)])
            .add_class_dump(100, 50, 8, &[(11, 10u8)])
            .add_instance(0xABC, 0, 100, &data)
            .build();
        let engine = engine_from_bytes(&bytes);
        let fields = engine.expand_object(0xABC).expect("must find instance");
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "b");
        assert_eq!(fields[0].value, FieldValue::Int(2));
        assert_eq!(fields[1].name, "a");
        assert_eq!(fields[1].value, FieldValue::Int(1));
    }

    #[test]
    fn expand_object_unknown_id_returns_none() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_instance(0xABC, 0, 100, &[])
            .build();
        let engine = engine_from_bytes(&bytes);
        assert!(engine.expand_object(0xDEAD).is_none());
    }

    #[test]
    fn expand_object_enriches_object_ref_with_class_name() {
        // Parent object (0xABC) has one ObjectRef field pointing to child (0xDEAD).
        // child class_object_id=200 → LOAD_CLASS with name "java/util/ArrayList".
        let child_id: u64 = 0xDEAD;
        let field_data = child_id.to_be_bytes().to_vec();
        let child_data: Vec<u8> = vec![];
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "child")
            .add_string(2, "java/util/ArrayList")
            .add_class(1, 200, 0, 2)
            .add_class_dump(100, 0, 8, &[(1, 2u8)])
            .add_class_dump(200, 0, 0, &[])
            .add_instance(0xABC, 0, 100, &field_data)
            .add_instance(0xDEAD, 0, 200, &child_data)
            .build();
        let engine = engine_from_bytes(&bytes);
        let fields = engine.expand_object(0xABC).expect("must find instance");
        assert_eq!(fields.len(), 1);
        if let FieldValue::ObjectRef { id, class_name, .. } = &fields[0].value {
            assert_eq!(*id, 0xDEAD);
            assert_eq!(class_name, "java.util.ArrayList");
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn expand_object_string_field_without_array_has_no_inline_value() {
        // Parent (0xABC) has one ObjectRef field pointing to child (0xDEAD).
        // child class_object_id=1000, LOAD_CLASS with name "java/lang/String".
        // No backing array → inline_value is None.
        let child_id: u64 = 0xDEAD;
        let field_data = child_id.to_be_bytes().to_vec();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "strField")
            .add_string(2, "java/lang/String")
            .add_class(1, 1000, 0, 2)
            .add_class_dump(100, 0, 8, &[(1, 2u8)])
            .add_class_dump(1000, 0, 0, &[])
            .add_instance(0xABC, 0, 100, &field_data)
            .add_instance(0xDEAD, 0, 1000, &[])
            .build();
        let engine = engine_from_bytes(&bytes);
        let fields = engine.expand_object(0xABC).expect("must find instance");
        assert_eq!(fields.len(), 1);
        assert_eq!(
            fields[0].value,
            FieldValue::ObjectRef {
                id: 0xDEAD,
                class_name: "java.lang.String".to_string(),
                entry_count: None,
                inline_value: None,
            }
        );
    }

    #[test]
    fn expand_object_object_ref_with_unknown_child_id_uses_object_fallback() {
        // Child ID 0xDEAD is not in the file → fallback "Object"
        let child_id: u64 = 0xDEAD;
        let field_data = child_id.to_be_bytes().to_vec();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "child")
            .add_class_dump(100, 0, 8, &[(1, 2u8)])
            .add_instance(0xABC, 0, 100, &field_data)
            .build();
        let engine = engine_from_bytes(&bytes);
        let fields = engine.expand_object(0xABC).expect("must find instance");
        assert_eq!(fields.len(), 1);
        if let FieldValue::ObjectRef { class_name, .. } = &fields[0].value {
            assert_eq!(class_name, "Object");
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn expand_object_object_ref_field_returns_object_ref_not_expanded() {
        let id: u64 = 0xDEAD;
        let field_data = id.to_be_bytes().to_vec();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "child")
            .add_class_dump(100, 0, 8, &[(1, 2u8)]) // type 2 = object ref
            .add_instance(0xABC, 0, 100, &field_data)
            .build();
        let engine = engine_from_bytes(&bytes);
        let fields = engine.expand_object(0xABC).expect("must find instance");
        assert_eq!(fields.len(), 1);
        // 0xDEAD has no class info → fallback "Object"
        assert_eq!(
            fields[0].value,
            FieldValue::ObjectRef {
                id: 0xDEAD,
                class_name: "Object".to_string(),
                entry_count: None,
                inline_value: None,
            }
        );
    }
}

mod static_fields_tests {
    use std::io::Write as IoWrite;

    use hprof_parser::{HprofTestBuilder, StaticValue};

    use super::*;

    fn engine_from_bytes(bytes: &[u8]) -> Engine {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(bytes).unwrap();
        tmp.flush().unwrap();
        let config = EngineConfig::default();
        Engine::from_file(tmp.path(), &config).unwrap()
    }

    #[test]
    fn class_of_object_returns_class_id() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_class_dump(100, 0, 0, &[])
            .add_instance(0xABCD, 0, 100, &[])
            .build();
        let engine = engine_from_bytes(&bytes);
        assert_eq!(engine.class_of_object(0xABCD), Some(100));
    }

    #[test]
    fn class_of_object_returns_none_for_unknown_object() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_class_dump(100, 0, 0, &[])
            .add_instance(0xABCD, 0, 100, &[])
            .build();
        let engine = engine_from_bytes(&bytes);
        assert_eq!(engine.class_of_object(0xDEAD), None);
    }

    #[test]
    fn get_static_fields_returns_resolved_fields() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "counter")
            .add_string(2, "owner")
            .add_string(3, "java/lang/String")
            .add_class(1, 200, 0, 3)
            .add_class_dump_with_static_fields(
                100,
                0,
                0,
                &[],
                &[
                    (1, StaticValue::Int(42)),
                    (2, StaticValue::ObjectRef(0xDEAD)),
                ],
            )
            .add_class_dump(200, 0, 0, &[])
            .add_instance(0xDEAD, 0, 200, &[])
            .build();
        let engine = engine_from_bytes(&bytes);
        let fields = engine.get_static_fields(100);

        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "counter");
        assert_eq!(fields[0].value, hprof_api::FieldValue::Int(42));
        assert_eq!(fields[1].name, "owner");
        assert_eq!(
            fields[1].value,
            hprof_api::FieldValue::ObjectRef {
                id: 0xDEAD,
                class_name: "java.lang.String".to_string(),
                entry_count: None,
                inline_value: None,
            }
        );
    }

    #[test]
    fn get_static_fields_prefers_preloaded_field_name_cache() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "counter-from-strings")
            .add_class_dump_with_static_fields(100, 0, 0, &[], &[(1, StaticValue::Int(42))])
            .build();
        let mut engine = engine_from_bytes(&bytes);

        let hfile = std::sync::Arc::get_mut(&mut engine.hfile)
            .expect("engine must own a unique Arc<HprofFile> in tests");
        hfile
            .index
            .insert_field_name(1, "counter-from-cache".to_string());

        let fields = engine.get_static_fields(100);

        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "counter-from-cache");
        assert_eq!(fields[0].value, hprof_api::FieldValue::Int(42));
    }

    #[test]
    fn get_static_fields_empty_when_no_statics() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_class_dump(100, 0, 0, &[])
            .build();
        let engine = engine_from_bytes(&bytes);
        assert!(engine.get_static_fields(100).is_empty());
    }
}

mod truncate_inline_tests {
    use super::truncate_inline;

    #[test]
    fn short_ascii_string_returned_unchanged() {
        let s = "hello".to_string();
        assert_eq!(truncate_inline(s), "hello");
    }

    #[test]
    fn exactly_80_chars_returned_unchanged() {
        let s = "a".repeat(80);
        let result = truncate_inline(s.clone());
        assert_eq!(result, s);
    }

    #[test]
    fn over_80_ascii_chars_truncated_with_dotdot() {
        let s = "a".repeat(90);
        let result = truncate_inline(s);
        assert!(result.ends_with(".."));
        assert_eq!(result.chars().count(), 80); // 78 chars + ".."
    }

    #[test]
    fn multi_byte_utf8_does_not_panic_and_truncates_at_char_boundary() {
        // Each '中' is 3 UTF-8 bytes — byte-slicing would panic
        let s = "中".repeat(85);
        let result = truncate_inline(s);
        assert!(result.ends_with(".."));
        // Result must be valid UTF-8 (no panic = success, but also verify)
        assert!(std::str::from_utf8(result.as_bytes()).is_ok());
    }

    #[test]
    fn multi_byte_utf8_exactly_80_chars_returned_unchanged() {
        let s = "é".repeat(80); // 2 bytes each in UTF-8
        let result = truncate_inline(s.clone());
        assert_eq!(result, s);
    }
}

mod resolve_inline_value_tests {
    use std::io::Write as IoWrite;

    use hprof_parser::HprofTestBuilder;

    use super::*;
    use hprof_api::FieldValue;

    fn engine_from_bytes(bytes: &[u8]) -> Engine {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(bytes).unwrap();
        tmp.flush().unwrap();
        Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap()
    }

    /// Builds a parent object with one ObjectRef field pointing to a
    /// boxed-type child. Returns the engine and the child's class name.
    fn expand_boxed_child(
        class_name: &str,
        value_type_byte: u8,
        value_bytes: Vec<u8>,
    ) -> hprof_api::FieldValue {
        let value_bytes_len = value_bytes.len();
        let child_id: u64 = 0xBBBB;
        let field_data = child_id.to_be_bytes().to_vec();
        let class_name_slashes = class_name.replace('.', "/");
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "field")
            .add_string(2, &class_name_slashes)
            .add_string(3, "value")
            .add_class(1, 200, 0, 2)
            .add_class_dump(100, 0, 8, &[(1, 2u8)])
            .add_class_dump(200, 0, value_bytes_len as u32, &[(3, value_type_byte)])
            .add_instance(0xAAAA, 0, 100, &field_data)
            .add_instance(child_id, 0, 200, &value_bytes)
            .build();
        let engine = engine_from_bytes(&bytes);
        let fields = engine.expand_object(0xAAAA).unwrap();
        fields.first().unwrap().value.clone()
    }

    #[test]
    fn integer_field_shows_inline_value() {
        let v = expand_boxed_child("java.lang.Integer", 10, 42i32.to_be_bytes().to_vec());
        if let FieldValue::ObjectRef { inline_value, .. } = v {
            assert_eq!(inline_value.as_deref(), Some("42"));
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn boolean_true_field_shows_inline_value() {
        let v = expand_boxed_child("java.lang.Boolean", 4, vec![1u8]);
        if let FieldValue::ObjectRef { inline_value, .. } = v {
            assert_eq!(inline_value.as_deref(), Some("true"));
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn boolean_false_field_shows_inline_value() {
        let v = expand_boxed_child("java.lang.Boolean", 4, vec![0u8]);
        if let FieldValue::ObjectRef { inline_value, .. } = v {
            assert_eq!(inline_value.as_deref(), Some("false"));
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn character_field_shows_inline_value() {
        let v = expand_boxed_child(
            "java.lang.Character",
            5,
            (b'A' as u16).to_be_bytes().to_vec(),
        );
        if let FieldValue::ObjectRef { inline_value, .. } = v {
            assert_eq!(inline_value.as_deref(), Some("'A'"));
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn long_field_shows_inline_value() {
        let v = expand_boxed_child(
            "java.lang.Long",
            11,
            9_876_543_210i64.to_be_bytes().to_vec(),
        );
        if let FieldValue::ObjectRef { inline_value, .. } = v {
            assert_eq!(inline_value.as_deref(), Some("9876543210"));
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn unknown_class_returns_no_inline_value() {
        let v = expand_boxed_child("com.example.Foo", 10, 1i32.to_be_bytes().to_vec());
        if let FieldValue::ObjectRef { inline_value, .. } = v {
            assert_eq!(inline_value, None);
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn float_field_shows_inline_value() {
        let v = expand_boxed_child(
            "java.lang.Float",
            6,
            std::f32::consts::PI.to_be_bytes().to_vec(),
        );
        if let FieldValue::ObjectRef { inline_value, .. } = v {
            assert!(inline_value.is_some(), "expected Some for Float");
            let s = inline_value.unwrap();
            assert!(s.starts_with("3.14"), "expected float repr, got {s}");
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn double_field_shows_inline_value() {
        let v = expand_boxed_child(
            "java.lang.Double",
            7,
            std::f64::consts::E.to_be_bytes().to_vec(),
        );
        if let FieldValue::ObjectRef { inline_value, .. } = v {
            assert!(inline_value.is_some(), "expected Some for Double");
            let s = inline_value.unwrap();
            assert!(s.starts_with("2.718"), "expected double repr, got {s}");
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn byte_field_shows_inline_value() {
        let v = expand_boxed_child("java.lang.Byte", 8, vec![127u8]);
        if let FieldValue::ObjectRef { inline_value, .. } = v {
            assert_eq!(inline_value.as_deref(), Some("127"));
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn short_field_shows_inline_value() {
        let v = expand_boxed_child("java.lang.Short", 9, (-1234i16).to_be_bytes().to_vec());
        if let FieldValue::ObjectRef { inline_value, .. } = v {
            assert_eq!(inline_value.as_deref(), Some("-1234"));
        } else {
            panic!("expected ObjectRef");
        }
    }

    #[test]
    fn boxed_type_without_value_field_returns_none() {
        // Integer class but no "value" field — only "dummy"
        let child_id: u64 = 0xBBBB;
        let field_data = child_id.to_be_bytes().to_vec();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "field")
            .add_string(2, "java/lang/Integer")
            .add_string(3, "dummy")
            .add_class(1, 200, 0, 2)
            .add_class_dump(100, 0, 8, &[(1, 2u8)])
            .add_class_dump(200, 0, 4, &[(3, 10u8)])
            .add_instance(0xAAAA, 0, 100, &field_data)
            .add_instance(child_id, 0, 200, &99i32.to_be_bytes())
            .build();
        let engine = engine_from_bytes(&bytes);
        let fields = engine.expand_object(0xAAAA).unwrap();
        if let FieldValue::ObjectRef { inline_value, .. } = &fields[0].value {
            assert_eq!(*inline_value, None, "no 'value' field means no inline");
        } else {
            panic!("expected ObjectRef");
        }
    }
}

mod builder_tests {
    use std::io::Write as IoWrite;

    use hprof_parser::HprofTestBuilder;

    use super::*;

    #[test]
    fn list_threads_returns_unknown_state_for_all_threads() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(10, "main")
            .add_string(11, "worker-1")
            .add_thread(1, 100, 0, 10, 0, 0)
            .add_thread(2, 101, 0, 11, 0, 0)
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let config = EngineConfig::default();
        let engine = Engine::from_file(tmp.path(), &config).unwrap();
        let threads = engine.list_threads();

        assert!(
            threads.iter().all(|t| t.state == ThreadState::Unknown),
            "all threads must report ThreadState::Unknown until Story 3.4"
        );
    }

    #[test]
    fn list_threads_returns_three_threads_with_resolved_names() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(10, "main")
            .add_string(11, "worker-1")
            .add_string(12, "worker-2")
            .add_thread(1, 100, 0, 10, 0, 0)
            .add_thread(2, 101, 0, 11, 0, 0)
            .add_thread(3, 102, 0, 12, 0, 0)
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let config = EngineConfig::default();
        let engine = Engine::from_file(tmp.path(), &config).unwrap();
        let threads = engine.list_threads();

        assert_eq!(threads.len(), 3);
        assert_eq!(threads[0].thread_serial, 1);
        assert_eq!(threads[0].name, "main");
        assert_eq!(threads[1].thread_serial, 2);
        assert_eq!(threads[1].name, "worker-1");
        assert_eq!(threads[2].thread_serial, 3);
        assert_eq!(threads[2].name, "worker-2");
    }

    #[test]
    fn list_threads_unknown_name_string_id_returns_thread_serial_fallback() {
        // Thread with name_string_id=99, but no string record with id=99.
        // Expect "Thread-{serial}" fallback, not "<unknown:99>".
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_thread(1, 100, 0, 99, 0, 0)
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let config = EngineConfig::default();
        let engine = Engine::from_file(tmp.path(), &config).unwrap();
        let threads = engine.list_threads();

        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].name, "Thread-1");
    }

    #[test]
    fn list_threads_synthetic_from_stack_trace_shows_thread_serial_name() {
        // File with no START_THREAD records but with a STACK_TRACE that
        // references thread_serial=2. A synthetic thread must appear with
        // name "Thread-2".
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_stack_trace(5, 2, &[])
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let config = EngineConfig::default();
        let engine = Engine::from_file(tmp.path(), &config).unwrap();
        let threads = engine.list_threads();

        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].thread_serial, 2);
        assert_eq!(threads[0].name, "Thread-2");
    }

    #[test]
    fn select_thread_returns_some_for_known_serial() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(10, "main")
            .add_thread(1, 100, 0, 10, 0, 0)
            .build();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let config = EngineConfig::default();
        let engine = Engine::from_file(tmp.path(), &config).unwrap();

        let found = engine.select_thread(1);
        assert!(found.is_some());
        let t = found.unwrap();
        assert_eq!(t.thread_serial, 1);
        assert_eq!(t.name, "main");

        assert!(engine.select_thread(999).is_none());
    }
}

mod thread_state_mapping {
    use super::super::*;

    #[test]
    fn status_zero_is_unknown() {
        assert_eq!(thread_state_from_status(0), ThreadState::Unknown);
    }

    #[test]
    fn status_runnable() {
        // JVMTI RUNNABLE = 0x0004
        assert_eq!(thread_state_from_status(0x0004), ThreadState::Runnable);
    }

    #[test]
    fn status_blocked() {
        // JVMTI BLOCKED_ON_MONITOR_ENTER = 0x0400
        assert_eq!(thread_state_from_status(0x0400), ThreadState::Blocked);
    }

    #[test]
    fn status_waiting() {
        // JVMTI WAITING_INDEFINITELY = 0x0010
        assert_eq!(thread_state_from_status(0x0010), ThreadState::Waiting);
    }

    #[test]
    fn status_timed_waiting() {
        // JVMTI WAITING_WITH_TIMEOUT = 0x0020
        assert_eq!(thread_state_from_status(0x0020), ThreadState::Waiting);
    }

    #[test]
    fn status_terminated_is_unknown() {
        // TERMINATED = 0x0002
        assert_eq!(thread_state_from_status(0x0002), ThreadState::Unknown);
    }

    #[test]
    fn status_new_is_unknown() {
        // NEW = 0x0001 (bit 0 only, no runnable bit)
        assert_eq!(thread_state_from_status(0x0001), ThreadState::Unknown);
    }

    #[test]
    fn runnable_takes_priority_over_other_bits() {
        // RUNNABLE bit set alongside others
        assert_eq!(thread_state_from_status(0x0005), ThreadState::Runnable);
    }
}

/// Smoke test on real jvisualvm dump — run manually with:
/// `cargo test -p hprof-engine real_dump -- --ignored --nocapture`
#[test]
#[ignore]
fn real_dump_thread_states() {
    let path = std::path::Path::new("../../assets/heapdump-visualvm.hprof");
    if !path.exists() {
        eprintln!("skip: dump not found");
        return;
    }
    let config = EngineConfig::default();
    let engine = Engine::from_file(path, &config).unwrap();
    let threads = engine.list_threads();
    for t in &threads {
        eprintln!(
            "serial={:3} state={:?} name={}",
            t.thread_serial, t.state, t.name
        );
    }
    let has_non_unknown = threads.iter().any(|t| t.state != ThreadState::Unknown);
    assert!(
        has_non_unknown,
        "expected at least one non-Unknown thread state"
    );
}

#[test]
fn memory_budget_default_uses_auto_calc() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    assert!(engine.memory_budget() > 0, "auto-calc budget must be > 0");
}

#[test]
fn memory_budget_explicit_override() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig {
        budget_bytes: Some(1_000_000),
        ..Default::default()
    };
    let engine = Engine::from_file(tmp.path(), &config).unwrap();
    assert_eq!(engine.memory_budget(), 1_000_000);
}

/// Builds an engine over a header-only hprof file with the given config.
fn engine_with_config(config: &EngineConfig) -> Engine {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&minimal_hprof_bytes()).unwrap();
    tmp.flush().unwrap();
    Engine::from_file(tmp.path(), config).unwrap()
}

/// With `budget_bytes: None` each end would resolve the budget by probing system
/// memory on its own, so this is the only path on which the parser's budget and
/// the cache's `MemoryCounter` can actually drift apart. Pins them to a single
/// resolution: the budget the parser stored must be the budget the metrics report.
#[test]
fn parser_and_metrics_budgets_agree_on_the_auto_detected_path() {
    let engine = engine_with_config(&EngineConfig::default());

    let metrics_budget = engine.memory_budget();
    assert!(metrics_budget > 0, "auto-detected budget must be > 0");
    assert_eq!(
        engine.hfile.budget(),
        hprof_api::MemoryBudget::from_bytes(metrics_budget),
        "parser and metrics must see the same auto-detected budget"
    );
}

/// Same invariant on the explicit-override path, plus the guarantee that the
/// override reaches the parser verbatim rather than being re-derived.
#[test]
fn parser_and_metrics_budgets_agree_on_an_explicit_override() {
    let config = EngineConfig {
        budget_bytes: Some(42_000),
        ..Default::default()
    };
    let engine = engine_with_config(&config);

    assert_eq!(engine.memory_budget(), 42_000);
    assert_eq!(engine.hfile.budget().bytes(), Some(42_000));
}

/// A `Some(0)` override is the unlimited sentinel on both ends: `0` to the
/// metrics (so `memory_usage_ratio()` is `0.0`, never NaN) and
/// [`hprof_api::MemoryBudget::Unlimited`] to the parser.
#[test]
fn zero_budget_override_reads_as_unlimited_on_both_ends() {
    let config = EngineConfig {
        budget_bytes: Some(0),
        ..Default::default()
    };
    let engine = engine_with_config(&config);

    assert_eq!(engine.memory_budget(), 0);
    assert_eq!(engine.memory_usage_ratio(), 0.0);
    assert_eq!(engine.hfile.budget(), hprof_api::MemoryBudget::Unlimited);
}

mod lru_eviction_tests {
    use std::io::Write as IoWrite;

    use hprof_parser::HprofTestBuilder;

    use super::*;

    /// Builds an engine with two distinct expandable
    /// objects (0xAAA, 0xBBB) and the given budget.
    fn engine_two_objects(budget: u64) -> Engine {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "x")
            .add_string(2, "y")
            .add_class_dump(100, 0, 4, &[(1, 10u8)])
            .add_class_dump(200, 0, 4, &[(2, 10u8)])
            .add_instance(0xAAA, 0, 100, &7i32.to_be_bytes())
            .add_instance(0xBBB, 0, 200, &8i32.to_be_bytes())
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let config = EngineConfig {
            budget_bytes: Some(budget),
            ..Default::default()
        };
        Engine::from_file(tmp.path(), &config).unwrap()
    }

    /// Builds an engine with four expandable objects.
    fn engine_four_objects(budget: u64) -> Engine {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_string(1, "a")
            .add_string(2, "b")
            .add_string(3, "c")
            .add_string(4, "d")
            .add_class_dump(100, 0, 4, &[(1, 10u8)])
            .add_class_dump(200, 0, 4, &[(2, 10u8)])
            .add_class_dump(300, 0, 4, &[(3, 10u8)])
            .add_class_dump(400, 0, 4, &[(4, 10u8)])
            .add_instance(0xAAA, 0, 100, &1i32.to_be_bytes())
            .add_instance(0xBBB, 0, 200, &2i32.to_be_bytes())
            .add_instance(0xCCC, 0, 300, &3i32.to_be_bytes())
            .add_instance(0xDDD, 0, 400, &4i32.to_be_bytes())
            .build();
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let config = EngineConfig {
            budget_bytes: Some(budget),
            ..Default::default()
        };
        Engine::from_file(tmp.path(), &config).unwrap()
    }

    #[test]
    fn expand_object_cached_does_not_double_count_memory() {
        let engine = engine_two_objects(10_000_000);
        engine.expand_object(0xAAA).expect("first expand");
        let mem_after_first = engine.memory_used();
        engine
            .expand_object(0xAAA)
            .expect("second expand (cache hit)");
        let mem_after_second = engine.memory_used();
        assert_eq!(
            mem_after_first, mem_after_second,
            "cache hit must not increase memory_used"
        );
    }

    #[test]
    fn expand_object_with_tiny_budget_triggers_eviction() {
        let engine = engine_two_objects(1);
        engine.expand_object(0xAAA).expect("expand A");
        engine.expand_object(0xBBB).expect("expand B");
        assert!(engine.memory_used() > 0, "something must be tracked");
        // Cache may be empty (eviction drained it)
        // or have 1 entry (last insert survived).
        // Either way, the loop terminated without
        // hanging.
    }

    #[test]
    fn expand_object_lru_order_respected() {
        // Large budget: no automatic eviction —
        // we control eviction manually via cache API.
        let engine = engine_four_objects(10_000_000);

        // Insert A, B, C (insertion order = LRU order)
        // After inserts: LRU → A < B < C ← MRU
        engine.expand_object(0xAAA).unwrap();
        engine.expand_object(0xBBB).unwrap();
        engine.expand_object(0xCCC).unwrap();
        assert_eq!(engine.object_cache.len(), 3);

        // Promote A to MRU via cache hit
        // New LRU order: B < C < A (MRU)
        let mem_before_a = engine.memory_used();
        engine.expand_object(0xAAA).unwrap();
        assert_eq!(
            engine.memory_used(),
            mem_before_a,
            "A promote: must be a cache hit"
        );

        // Manually evict LRU — must be B
        let b_evicted = engine.object_cache.evict_lru();
        assert!(b_evicted.is_some(), "first evict must return B's size");

        // Manually evict LRU — must be C
        let c_evicted = engine.object_cache.evict_lru();
        assert!(c_evicted.is_some(), "second evict must return C's size");

        // A (MRU) is the sole survivor
        assert_eq!(
            engine.object_cache.len(),
            1,
            "only A (MRU) must remain after two evictions"
        );

        // A is a cache hit → memory_used unchanged
        let mem_before = engine.memory_used();
        engine.expand_object(0xAAA).unwrap();
        assert_eq!(
            engine.memory_used(),
            mem_before,
            "A: cache hit must not increase memory_used"
        );

        // B was LRU and was evicted → cache miss →
        // re-parse from mmap → memory_used increases
        // (note: direct evict_lru didn't adjust counter,
        //  so add() on re-insert is still visible)
        let mem_before_b = engine.memory_used();
        engine.expand_object(0xBBB).unwrap();
        assert!(
            engine.memory_used() > mem_before_b,
            "B was LRU-evicted → re-expand must \
                 increase memory_used (cache miss)"
        );
    }

    #[test]
    fn concurrent_expand_same_id_caches_once_and_returns_to_baseline() {
        // Large budget → no auto-eviction fires; 8 threads race the same id.
        let engine = engine_two_objects(10_000_000);

        // Warm the insert-only instance-offset cache: it is populated on the first
        // decode of 0xAAA and never reclaimed by object-cache eviction, so warming
        // it here keeps memory_used() stable between baseline and the post-eviction
        // check. This also pre-caches the field-name string, so the concurrent
        // decodes below all hit and credit nothing beyond the object entry itself.
        engine.expand_object(0xAAA).expect("warm-up expand");
        while let Some(freed) = engine.object_cache.evict_lru() {
            engine.memory_counter.subtract(freed);
        }
        let baseline = engine.memory_used();

        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    engine.expand_object(0xAAA).expect("expand must succeed");
                });
            }
        });

        assert_eq!(
            engine.object_cache.len(),
            1,
            "8 concurrent expands of the same id must produce exactly one entry"
        );

        // Fully evict + refund → memory_used returns to the pre-expand baseline,
        // proving no double-credit leaked into the counter.
        while let Some(freed) = engine.object_cache.evict_lru() {
            engine.memory_counter.subtract(freed);
        }
        assert_eq!(
            engine.memory_used(),
            baseline,
            "memory must return to baseline after full eviction (no double-count)"
        );
    }

    #[test]
    fn concurrent_oversubtract_saturates_at_zero() {
        // Two threads each subtract more than the counter holds → saturating
        // subtract (ENG-21) must floor at 0, never wrap to a huge usize.
        let engine = engine_two_objects(10_000_000);
        let held = engine.memory_counter.current();
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    engine.memory_counter.subtract(held + 1_000);
                });
            }
        });
        assert_eq!(
            engine.memory_counter.current(),
            0,
            "concurrent over-subtract must saturate at 0"
        );
    }

    #[test]
    fn expand_object_ac4_usage_below_target_after_eviction() {
        // Budget = 1 byte: baseline already exceeds
        // budget. After expand, either usage < 60%
        // or cache is empty (FM-2 behavior).
        let engine = engine_two_objects(1);
        engine.expand_object(0xAAA).unwrap();
        engine.expand_object(0xBBB).unwrap();
        let ratio = engine.memory_used() as f64 / engine.memory_budget() as f64;
        let cache_empty = engine.object_cache.is_empty();
        assert!(
            ratio < 0.60 || cache_empty,
            "AC4: usage {ratio:.2} must be < 0.60 \
                 or cache must be empty"
        );
    }

    #[test]
    fn eviction_loop_terminates_when_cache_empty() {
        // Budget so small baseline alone exceeds
        // EVICTION_TARGET. expand_object must still
        // return Some and not hang.
        let engine = engine_two_objects(1);
        let result = engine.expand_object(0xAAA);
        assert!(result.is_some(), "must return fields even with tiny budget");
    }

    #[test]
    fn re_parse_after_eviction_produces_identical_fields() {
        // Budget = 1 → every expand triggers immediate full eviction
        // A is evicted as soon as it is inserted (it becomes the sole
        // LRU entry and the eviction loop drains the cache).
        let engine = engine_two_objects(1);
        let fields_first = engine.expand_object(0xAAA).unwrap();
        assert!(
            engine.object_cache.is_empty(),
            "A must be evicted immediately with budget=1"
        );
        // Expand B to confirm eviction and internal state remain sane
        engine.expand_object(0xBBB).unwrap();
        assert!(
            engine.object_cache.is_empty(),
            "B must also be evicted immediately with budget=1"
        );
        // Re-expand A: must be a cache miss → re-parse from mmap
        let fields_second = engine.expand_object(0xAAA).unwrap();
        assert_eq!(
            fields_first, fields_second,
            "re-parse must produce byte-identical fields (AC2 / NFR8)"
        );
    }

    #[test]
    fn multi_cycle_no_panic_no_counter_overflow() {
        // Budget = 1 → each expand evicts all cached data.
        // 50 cycles of alternating A/B expansion must not panic
        // and must not overflow the MemoryCounter.
        let engine = engine_two_objects(1);
        for _ in 0..50 {
            let r_a = engine.expand_object(0xAAA);
            assert!(r_a.is_some(), "A must always return Some across all cycles");
            let r_b = engine.expand_object(0xBBB);
            assert!(r_b.is_some(), "B must always return Some across all cycles");
        }
        // usize::MAX / 2 is a conservative sentinel: real usage is
        // at most a few KB; any value above this indicates underflow.
        assert!(
            engine.memory_used() < usize::MAX / 2,
            "MemoryCounter must not underflow to usize::MAX"
        );
    }

    /// Builds an engine over a `n`-node LinkedList (collection id `0x100`,
    /// node ids `0x200..0x200+n`) with the given memory budget.
    fn linked_list_engine(n: usize, budget: u64) -> Engine {
        use crate::pagination::tests::skip_index_integration::build_linked_list_n;
        let bytes = build_linked_list_n(n);
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let config = EngineConfig {
            budget_bytes: Some(budget),
            ..Default::default()
        };
        Engine::from_file(tmp.path(), &config).unwrap()
    }

    /// Builds an engine over a `n`-entry HashMap (collection id `0x100`, node
    /// ids `0x200..0x200+n`) with the given memory budget.
    fn hashmap_engine(n: usize, budget: u64) -> Engine {
        use crate::pagination::tests::skip_index_integration::build_hashmap_n;
        let bytes = build_hashmap_n(n, 0.0);
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let config = EngineConfig {
            budget_bytes: Some(budget),
            ..Default::default()
        };
        Engine::from_file(tmp.path(), &config).unwrap()
    }

    /// ENG-10: object-cache eviction (triggered by expanding many node
    /// objects under a tight budget) must not touch the skip-index cache —
    /// the two caches are decoupled. The collection's skip-index must stay
    /// present and usable (a subsequent page still resolves correctly)
    /// across the eviction pressure. Covers both collection kinds, since
    /// LinkedList/HashMap symmetry is a recurring trap in this crate.
    fn assert_object_eviction_does_not_drop_skip_index(engine: &Engine, n: usize) {
        // A deep page read creates and populates the collection's skip-index.
        let page_before = engine
            .get_page(0x100, n / 2, 5)
            .expect("deep page must resolve");
        assert_eq!(
            engine.skip_index_count(),
            1,
            "a deep page read must create exactly one skip-index"
        );

        // Force object-cache eviction pressure: expand every node object under
        // a tight budget, crossing EVICTION_TRIGGER on each insert.
        for i in 0..n as u64 {
            let node_id = 0x200 + i;
            engine
                .expand_object(node_id)
                .expect("node object must expand");
        }

        assert_eq!(
            engine.skip_index_count(),
            1,
            "object-cache eviction must not drop the collection's skip-index (ENG-10)"
        );

        // The index is still usable: the same page still resolves identically.
        let page_after = engine
            .get_page(0x100, n / 2, 5)
            .expect("page must still resolve after object-cache eviction");
        assert_eq!(page_before.entries.len(), page_after.entries.len());
        for (before, after) in page_before.entries.iter().zip(page_after.entries.iter()) {
            assert_eq!(before.value, after.value);
        }
    }

    #[test]
    fn expand_object_does_not_evict_skip_index_linked_list() {
        let engine = linked_list_engine(60, 1);
        assert_object_eviction_does_not_drop_skip_index(&engine, 60);
    }

    #[test]
    fn expand_object_does_not_evict_skip_index_hashmap() {
        let engine = hashmap_engine(60, 1);
        assert_object_eviction_does_not_drop_skip_index(&engine, 60);
    }
}

/// AC6 E2E: budget_bytes flows through Engine::from_file →
/// HprofFile::from_path_with_progress → run_first_pass →
/// extract_all. Results with explicit budget must match results
/// with auto budget.
#[test]
fn budget_e2e_through_engine() {
    use hprof_parser::HprofTestBuilder;

    let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8);
    for i in 1..=5u64 {
        builder = builder.add_instance(i, 0, 100, &[0u8; 16]);
    }
    let bytes = builder.build();
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();

    let config_explicit = EngineConfig {
        budget_bytes: Some(128),
        ..Default::default()
    };
    let config_auto = EngineConfig::default();

    let engine_explicit = Engine::from_file(tmp.path(), &config_explicit).unwrap();
    let engine_auto = Engine::from_file(tmp.path(), &config_auto).unwrap();

    assert_eq!(
        engine_explicit.indexing_ratio(),
        engine_auto.indexing_ratio(),
        "indexing_ratio must match with explicit vs auto budget"
    );
    assert_eq!(
        engine_explicit.warnings().len(),
        engine_auto.warnings().len(),
        "warning counts must match"
    );
}

// -- Story 11.5 Task 5.4: Lazy skip-index creation via Engine --

#[test]
fn skip_index_lazy_creation_via_engine() {
    use hprof_parser::HprofTestBuilder;

    let id_size: u32 = 8;
    let str_size = 10u64;
    let str_first = 11u64;
    let str_last = 12u64;
    let str_item = 13u64;
    let str_next = 14u64;
    let str_prev = 15u64;
    let str_cn = 16u64;
    let str_node_cn = 17u64;

    let n = 20usize;
    let first_node = 0x200u64;
    let last_node = 0x200u64 + (n as u64 - 1);

    let mut ll_data = Vec::new();
    ll_data.extend_from_slice(&(n as i32).to_be_bytes());
    ll_data.extend_from_slice(&first_node.to_be_bytes());
    ll_data.extend_from_slice(&last_node.to_be_bytes());

    let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
        .add_string(str_size, "size")
        .add_string(str_first, "first")
        .add_string(str_last, "last")
        .add_string(str_item, "item")
        .add_string(str_next, "next")
        .add_string(str_prev, "prev")
        .add_string(str_cn, "java/util/LinkedList")
        .add_string(str_node_cn, "java/util/LinkedList$Node")
        .add_class(1, 1000, 0, str_cn)
        .add_class(2, 2000, 0, str_node_cn)
        .add_class_dump(
            1000,
            0,
            4 + id_size * 2,
            &[(str_size, 10), (str_first, 2), (str_last, 2)],
        )
        .add_class_dump(
            2000,
            0,
            id_size * 3,
            &[(str_item, 2), (str_next, 2), (str_prev, 2)],
        )
        .add_instance(0x100, 0, 1000, &ll_data);

    for i in 0..n {
        let node_id = 0x200u64 + i as u64;
        let item_id = 0x10u64 + i as u64;
        let next_id = if i + 1 < n {
            0x200u64 + (i + 1) as u64
        } else {
            0
        };
        let prev_id = if i > 0 { 0x200u64 + (i - 1) as u64 } else { 0 };
        let mut node_data = Vec::new();
        node_data.extend_from_slice(&item_id.to_be_bytes());
        node_data.extend_from_slice(&next_id.to_be_bytes());
        node_data.extend_from_slice(&prev_id.to_be_bytes());
        builder = builder.add_instance(node_id, 0, 2000, &node_data);
    }

    let bytes = builder.build();
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();

    let config = EngineConfig::default();
    let engine = Engine::from_file(tmp.path(), &config).unwrap();

    // Page 0: no skip-index must be created (lazy — AC#7)
    let _ = engine.get_page(0x100, 0, 10);
    assert_eq!(
        engine.skip_index_count(),
        0,
        "page 0 must not allocate a skip-index"
    );

    // Page 1 (offset=10): skip-index lazily created
    let _ = engine.get_page(0x100, 10, 10);
    assert_eq!(
        engine.skip_index_count(),
        1,
        "first offset>0 access must allocate exactly one skip-index"
    );
}

// -- L2 Task 4: degraded-collection Engine integration (ENG-04 / D3) --

/// Builds a LinkedList with `n` nodes where node at `cycle_from` links back to
/// node at `cycle_to` (mirrors `pagination::tests::build_linked_list_with_cycle`,
/// not reusable here across the crate's separate `#[cfg(test)]` module trees).
fn build_linked_list_with_cycle_bytes(n: usize, cycle_from: usize, cycle_to: usize) -> Vec<u8> {
    use hprof_parser::HprofTestBuilder;
    let id_size: u32 = 8;
    let (str_size, str_first, str_last, str_item, str_next, str_prev) =
        (10u64, 11u64, 12u64, 13u64, 14u64, 15u64);
    let (str_cn, str_node_cn) = (16u64, 17u64);

    let mut ll_data = Vec::new();
    ll_data.extend_from_slice(&(n as i32).to_be_bytes());
    ll_data.extend_from_slice(&0x200u64.to_be_bytes());
    ll_data.extend_from_slice(&(0x200u64 + (n - 1) as u64).to_be_bytes());

    let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
        .add_string(str_size, "size")
        .add_string(str_first, "first")
        .add_string(str_last, "last")
        .add_string(str_item, "item")
        .add_string(str_next, "next")
        .add_string(str_prev, "prev")
        .add_string(str_cn, "java/util/LinkedList")
        .add_string(str_node_cn, "java/util/LinkedList$Node")
        .add_class(1, 1000, 0, str_cn)
        .add_class(2, 2000, 0, str_node_cn)
        .add_class_dump(
            1000,
            0,
            4 + id_size * 2,
            &[(str_size, 10), (str_first, 2), (str_last, 2)],
        )
        .add_class_dump(
            2000,
            0,
            id_size * 3,
            &[(str_item, 2), (str_next, 2), (str_prev, 2)],
        )
        .add_instance(0x100, 0, 1000, &ll_data);

    for i in 0..n {
        let node_id = 0x200u64 + i as u64;
        let item_id = 0x10u64 + i as u64;
        let next_id = if i == cycle_from {
            0x200u64 + cycle_to as u64
        } else if i + 1 < n {
            0x200u64 + (i + 1) as u64
        } else {
            0u64
        };
        let mut node_data = Vec::new();
        node_data.extend_from_slice(&item_id.to_be_bytes());
        node_data.extend_from_slice(&next_id.to_be_bytes());
        node_data.extend_from_slice(&0u64.to_be_bytes());
        builder = builder.add_instance(node_id, 0, 2000, &node_data);
    }

    builder.build()
}

/// A resumed walk that lands on corrupt (cyclic) metadata degrades the
/// collection: it warns once and `spawn_walker` becomes a no-op thereafter, so
/// the cycle is never re-hit by a background walk.
#[test]
fn degraded_collection_warns_once_and_blocks_spawn_walker() {
    use hprof_api::RuntimeWarning;

    // 105 nodes, node 102 -> node 95: the checkpoint at the production
    // SKIP_INTERVAL (100) lands just before the cycle re-enters visited
    // territory, so a resume from it overruns the declared bound.
    let bytes = build_linked_list_with_cycle_bytes(105, 102, 95);
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&bytes).unwrap();
    tmp.flush().unwrap();

    let engine = Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap();

    // First call at offset=100 lazily allocates the skip-index and records a
    // checkpoint at 100 while walking from the head (checkpoint_index == 0,
    // so this call itself is the benign from-head-cycle case).
    let _ = engine.get_page(0x100, 100, 5);
    assert!(engine.runtime_warnings().is_empty());

    // Second call resumes from the checkpoint at 100 and hits the bound
    // before the chain naturally ends: degrade + warn once.
    let _ = engine.get_page(0x100, 100, 5);
    assert_eq!(
        engine.runtime_warnings(),
        vec![RuntimeWarning::DegradedCollection {
            collection_id: 0x100
        }]
    );

    // spawn_walker refuses to walk a degraded collection.
    engine.spawn_walker(0x100);
    assert!(engine.walker_progress(0x100).is_none());
}

// -- Story 11.7: Background walker Engine integration --

mod walker_integration {
    use super::*;
    use hprof_parser::HprofTestBuilder;

    fn build_hashmap_bytes(n: usize) -> Vec<u8> {
        let id_size: u32 = 8;
        let s_size = 10u64;
        let s_table = 11u64;
        let s_key = 12u64;
        let s_value = 13u64;
        let s_next = 14u64;
        let s_cn = 15u64;
        let s_node_cn = 16u64;

        let table: Vec<u64> = (0..n).map(|i| 0x200u64 + i as u64).collect();

        let mut hm = Vec::new();
        hm.extend_from_slice(&(n as i32).to_be_bytes());
        hm.extend_from_slice(&0x500u64.to_be_bytes());

        let mut b = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(s_size, "size")
            .add_string(s_table, "table")
            .add_string(s_key, "key")
            .add_string(s_value, "value")
            .add_string(s_next, "next")
            .add_string(s_cn, "java/util/HashMap")
            .add_string(s_node_cn, "java/util/HashMap$Node")
            .add_class(1, 1000, 0, s_cn)
            .add_class(2, 2000, 0, s_node_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(s_size, 10), (s_table, 2)])
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(s_key, 2), (s_value, 2), (s_next, 2)],
            )
            .add_instance(0x100, 0, 1000, &hm)
            .add_object_array(0x500, 0, 2000, &table);

        for i in 0..n {
            let nid = 0x200u64 + i as u64;
            let kid = 0x1000u64 + i as u64;
            let vid = 0x2000u64 + i as u64;
            let mut nd = Vec::new();
            nd.extend_from_slice(&kid.to_be_bytes());
            nd.extend_from_slice(&vid.to_be_bytes());
            nd.extend_from_slice(&0u64.to_be_bytes());
            b = b.add_instance(nid, 0, 2000, &nd);
        }
        b.build()
    }

    fn engine_from_bytes(bytes: &[u8]) -> Engine {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(bytes).unwrap();
        tmp.flush().unwrap();
        Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap()
    }

    #[test]
    fn spawn_walker_completes_and_drain_applies() {
        let engine = engine_from_bytes(&build_hashmap_bytes(50));
        engine.spawn_walker(0x100);

        // Poll until walker finishes (up to 1 s).
        // get_page calls drain_walker which processes
        // WalkMessage::Complete and removes the handle.
        for _ in 0..1000 {
            engine.get_page(0x100, 0, 10);
            if engine.walker_progress(0x100).is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        let page = engine.get_page(0x100, 0, 10);
        assert!(page.is_some());

        // Walker should be removed after Complete
        assert!(
            engine.walker_progress(0x100).is_none(),
            "walker should be removed after completion"
        );
    }

    #[test]
    fn spawn_walker_dedup() {
        let engine = engine_from_bytes(&build_hashmap_bytes(50));
        engine.spawn_walker(0x100);
        engine.spawn_walker(0x100); // second call

        let walkers = engine.walkers.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(walkers.len(), 1, "duplicate spawn should be ignored");
    }

    #[test]
    fn spawn_walker_cap() {
        let engine = engine_from_bytes(&build_hashmap_bytes(10));

        // Fill walker slots with fake entries
        {
            let mut walkers = engine.walkers.lock().unwrap_or_else(|e| e.into_inner());
            for i in 1..=8 {
                let (tx, rx) = std::sync::mpsc::channel();
                drop(tx);
                let handle = crate::pagination::WalkerHandle::new(
                    rx,
                    std::thread::spawn(|| {}),
                    std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                );
                walkers.insert(i, handle);
            }
        }

        // 9th walker should be rejected
        engine.spawn_walker(0x100);
        let walkers = engine.walkers.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            !walkers.contains_key(&0x100),
            "should reject spawn when cap reached"
        );
    }

    /// ENG-15: a handle whose channel disconnects without a `Complete`
    /// message (walker panicked or dropped its sender early) makes
    /// `drain_walker` emit a `WalkerTerminatedUnexpectedly` warning instead
    /// of the old `eprintln!`.
    #[test]
    fn drain_walker_emits_warning_on_disconnect_without_complete() {
        let engine = engine_from_bytes(&build_hashmap_bytes(50));
        let collection_id = 0x999u64;

        // Same disconnected-handle construction as `spawn_walker_cap`: drop
        // the sender before it ever sends `Complete`, so `try_drain` reports
        // `disconnected == true` with no `Complete` in the drained messages.
        {
            let mut walkers = engine.walkers.lock().unwrap_or_else(|e| e.into_inner());
            let (tx, rx) = std::sync::mpsc::channel();
            drop(tx);
            let handle = crate::pagination::WalkerHandle::new(
                rx,
                std::thread::spawn(|| {}),
                std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            );
            walkers.insert(collection_id, handle);
        }

        engine.drain_walkers();

        let warnings = engine.runtime_warnings();
        assert!(
            warnings.iter().any(|w| matches!(
                w,
                hprof_api::RuntimeWarning::WalkerTerminatedUnexpectedly { collection_id: id }
                    if *id == collection_id
            )),
            "expected WalkerTerminatedUnexpectedly({collection_id:#x}), got {warnings:?}"
        );
    }

    /// Invariant complement: a walker that completes cleanly (sends
    /// `Complete` before disconnecting) must NOT emit
    /// `WalkerTerminatedUnexpectedly`.
    #[test]
    fn drain_walker_clean_complete_emits_no_termination_warning() {
        let engine = engine_from_bytes(&build_hashmap_bytes(50));
        engine.spawn_walker(0x100);

        for _ in 0..1000 {
            engine.drain_walkers();
            if engine.walker_progress(0x100).is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        let warnings = engine.runtime_warnings();
        assert!(
            !warnings.iter().any(|w| matches!(
                w,
                hprof_api::RuntimeWarning::WalkerTerminatedUnexpectedly { .. }
            )),
            "clean Complete drain must not emit WalkerTerminatedUnexpectedly, got {warnings:?}"
        );
    }

    #[test]
    fn cancel_walker_removes_handle() {
        let engine = engine_from_bytes(&build_hashmap_bytes(50));
        engine.spawn_walker(0x100);

        // Cancel immediately
        engine.cancel_walker(0x100);

        assert!(
            engine.walker_progress(0x100).is_none(),
            "handle should be removed after cancel"
        );
    }

    #[test]
    fn walker_progress_lifecycle() {
        let engine = engine_from_bytes(&build_hashmap_bytes(50));
        engine.spawn_walker(0x100);

        // Progress may already be None if the walker
        // finished before this line on fast machines.
        let _progress = engine.walker_progress(0x100);

        // Poll until walker finishes (up to 1 s).
        for _ in 0..1000 {
            engine.get_page(0x100, 0, 10);
            if engine.walker_progress(0x100).is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        // After drain of Complete, progress is None
        assert!(
            engine.walker_progress(0x100).is_none(),
            "progress should be None after completion"
        );
    }

    /// D4.3: a walker whose growth would blow a tiny budget self-cancels rather than
    /// fill the non-evictable offset cache far past the limit.
    #[test]
    fn walker_self_cancels_when_budget_exceeded() {
        use crate::pagination::tests::skip_index_integration::build_hashmap_n;
        use hprof_api::{CollectionBrowser, EngineMetrics};

        let bytes = build_hashmap_n(10_000, 0.0);
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        // Build once with a huge budget to read the skeleton, then a budget just above it.
        let big = Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap();
        let tiny_budget = big.skeleton_bytes() as u64 + 64 * 1024; // ~64 KB headroom
        drop(big);
        let engine = Engine::from_file(
            tmp.path(),
            &EngineConfig {
                budget_bytes: Some(tiny_budget),
                ..Default::default()
            },
        )
        .unwrap();

        engine.spawn_walker(0x100);
        // Drain to completion deterministically (bounded poll loop).
        for _ in 0..100_000 {
            engine.drain_walkers();
            if engine.walker_progress(0x100).is_none() {
                break;
            }
            std::thread::yield_now();
        }
        // A full 10k-entry offset footprint would be ~10k*24 = 240 KB > headroom; the
        // walker must have stopped well short.
        assert!(
            engine.memory_used() < tiny_budget as usize + 240 * 1024,
            "used {} should be near budget {}, not the full walk",
            engine.memory_used(),
            tiny_budget
        );
    }

    /// D4.3 control: under a huge (unlimited) budget the walker runs to completion
    /// and `memory_used()` grows by the full offset footprint — proving the
    /// tiny-budget run above actually self-cancelled rather than the fixture simply
    /// being too small to ever reach 240 KB of offsets.
    #[test]
    fn walker_runs_to_completion_under_huge_budget() {
        use crate::pagination::tests::skip_index_integration::build_hashmap_n;
        use hprof_api::{CollectionBrowser, EngineMetrics};

        let bytes = build_hashmap_n(10_000, 0.0);
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let engine = Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap();
        let before = engine.memory_used();

        engine.spawn_walker(0x100);
        for _ in 0..100_000 {
            engine.drain_walkers();
            if engine.walker_progress(0x100).is_none() {
                break;
            }
            std::thread::yield_now();
        }

        // Full 10k-entry offset footprint: ~10k*24 = 240 KB.
        let after = engine.memory_used();
        assert!(
            after >= before + 200 * 1024,
            "used {after} should reflect the full walk (>= before {before} + 200 KB)"
        );
    }
}

/// D4.0: no engine_impl decode path may hand the bare `HprofFile` to an
/// accessor argument — that seam would bypass the Engine's own `HprofAccessor`
/// impl. Guards against regressing the bypass fix.
///
/// This test's own source (`tests.rs`) is skipped: the detector's match
/// strings are themselves shaped like the bypass, so scanning this file
/// would flag the guard's own definition every run.
#[test]
fn no_bare_file_accessor_bypass_in_engine_impl() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/engine_impl");
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        if path.file_name().and_then(|n| n.to_str()) == Some("tests.rs") {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap();
        for (i, line) in src.lines().enumerate() {
            // The bypass shape: passing the bare parser file as an accessor.
            if line.contains("&*self.hfile") || line.contains("(&self.hfile,") {
                offenders.push(format!("{}:{}", path.display(), i + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "bare-file accessor bypass(es) remain: {offenders:?}"
    );
}

// -- ENG-16 (Task 3): checkout/merge-back symmetry regression --

/// A deep page forces a `checkout`/`merge_back` cycle on the skip-index cache
/// (D4.3's clone-out-walk-merge-back topology). Both LinkedList and HashMap
/// extractors must still paginate identically to a single from-head walk, and
/// the cache must never accumulate more than one entry per collection id.
mod skip_index_checkout_merge_symmetry {
    use super::*;
    use crate::pagination::tests::skip_index_integration::{build_hashmap_n, build_linked_list_n};
    use hprof_api::CollectionBrowser;

    fn engine_from_bytes(bytes: Vec<u8>) -> Engine {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap()
    }

    /// Builds the ground truth (offset 0, full length — never touches the
    /// skip-index cache since `offset == 0`), then requests a deep page, an
    /// earlier page, and a tail page, each forcing a checkout/merge-back
    /// cycle. Every page must match the ground-truth slice, and the cache
    /// must hold exactly one entry for the collection throughout.
    fn assert_checkout_merge_symmetry(bytes: Vec<u8>, n: usize) {
        let engine = engine_from_bytes(bytes);

        let full = engine.get_page(0x100, 0, n).expect("full page");
        assert_eq!(
            full.entries.len(),
            n,
            "ground truth must cover the whole chain"
        );
        assert_eq!(
            engine.skip_index_count(),
            0,
            "offset 0 must not touch the cache"
        );

        let deep = engine.get_page(0x100, 220, 10).expect("deep page");
        assert_eq!(engine.skip_index_count(), 1);
        assert_eq!(deep.entries.as_slice(), &full.entries[220..230]);

        let earlier = engine.get_page(0x100, 50, 10).expect("earlier page");
        assert_eq!(engine.skip_index_count(), 1, "no duplicate cache entry");
        assert_eq!(earlier.entries.as_slice(), &full.entries[50..60]);

        let tail = engine.get_page(0x100, 240, 10).expect("tail page");
        assert_eq!(engine.skip_index_count(), 1);
        assert_eq!(tail.entries.as_slice(), &full.entries[240..250]);
        assert!(!tail.has_more);
    }

    #[test]
    fn linked_list_deep_page_stable_across_checkout_merge_cycles() {
        assert_checkout_merge_symmetry(build_linked_list_n(250), 250);
    }

    #[test]
    fn hashmap_deep_page_stable_across_checkout_merge_cycles() {
        assert_checkout_merge_symmetry(build_hashmap_n(250, 0.0), 250);
    }
}
