//! The contract a navigation engine fulfils for a frontend.
//!
//! Four sub-traits — [`ThreadNavigation`], [`ObjectInspector`], [`CollectionBrowser`],
//! [`EngineMetrics`] — composed by [`NavigationEngine`]. A consumer that needs only one facet
//! (a non-interactive CLI, say) can depend on that sub-trait alone.
//!
//! Implemented by `hprof_engine::Engine`; consumed generically by `hprof-tui`.

use crate::RuntimeWarning;
use crate::view_model::{CollectionPage, FieldInfo, FrameInfo, ThreadInfo, VariableInfo};

/// Thread listing and stack inspection.
pub trait ThreadNavigation {
    /// Returns all threads indexed in the heap dump,
    /// with names resolved from structural strings.
    /// Sorted by `thread_serial` for determinism.
    fn list_threads(&self) -> Vec<ThreadInfo>;

    /// Returns `Some(ThreadInfo)` for the given
    /// `thread_serial`, `None` if not found.
    fn select_thread(&self, thread_serial: u32) -> Option<ThreadInfo>;

    /// Returns the stack frames for the given thread
    /// serial.
    fn get_stack_frames(&self, thread_serial: u32) -> Vec<FrameInfo>;

    /// Returns the local variables for the given frame
    /// ID.
    fn get_local_variables(&self, frame_id: u64) -> Vec<VariableInfo>;
}

/// Object field expansion and class inspection.
pub trait ObjectInspector {
    /// Expands an object and returns its decoded fields.
    ///
    /// Returns `None` if `object_id` does not resolve to an object the
    /// implementation can decode.
    fn expand_object(&self, object_id: u64) -> Option<std::sync::Arc<[FieldInfo]>>;

    /// Returns the class object ID of an instance
    /// object.
    ///
    /// Returns `None` when `object_id` cannot be
    /// resolved to an instance.
    fn class_of_object(&self, object_id: u64) -> Option<u64>;

    /// Returns static fields for a class object as
    /// resolved [`FieldInfo`] rows.
    ///
    /// Returns an empty vector when the class has no
    /// static fields or the class dump is unavailable.
    fn get_static_fields(&self, class_object_id: u64) -> Vec<FieldInfo>;

    /// Resolves the content of a `java.lang.String`
    /// object from the hprof file.
    ///
    /// Returns `Some(value)` if the String's backing
    /// primitive array is found and decoded, `None` if
    /// the object or its backing array cannot be
    /// located.
    fn resolve_string(&self, object_id: u64) -> Option<String>;
}

/// Collection pagination and background walkers.
pub trait CollectionBrowser {
    /// Returns a page of entries from a paginated
    /// collection.
    ///
    /// Returns `None` if the object is not found, not a
    /// supported collection type, or cannot be paginated.
    fn get_page(&self, collection_id: u64, offset: usize, limit: usize) -> Option<CollectionPage>;

    /// Spawns a background walker for the given
    /// collection. Default no-op for engines that don't
    /// support it.
    fn spawn_walker(&self, _collection_id: u64) {}

    /// Cancels an active walker for the given
    /// collection. Default no-op.
    fn cancel_walker(&self, _collection_id: u64) {}

    /// Drains completed background walkers, applying
    /// pending skip-index checkpoints. Call once per
    /// tick to keep walker state up-to-date.
    fn drain_walkers(&self) {}

    /// Returns the walker progress (entry count) for
    /// the given collection, or `None` if no walker is
    /// active.
    fn walker_progress(&self, _collection_id: u64) -> Option<usize> {
        None
    }
}

/// Memory budget and indexing status.
pub trait EngineMetrics {
    /// Returns total bytes currently tracked by the
    /// memory budget counter (PreciseIndex + thread
    /// cache + any expanded objects/pages).
    fn memory_used(&self) -> usize;

    /// Returns the memory budget in bytes: the ceiling [`memory_used`](Self::memory_used)
    /// is allowed to reach before the implementor evicts.
    ///
    /// `0` is the sentinel for *unlimited* — no eviction ever happens. An implementor
    /// that has no budget configured, or fails to detect one, must return `0`, not a
    /// value meaning "no memory available": [`memory_usage_ratio`](Self::memory_usage_ratio)
    /// treats `0` as "0% used, unbounded headroom".
    fn memory_budget(&self) -> u64;

    /// Returns the byte size of the non-evictable
    /// skeleton — the `PreciseIndex` held permanently
    /// in `HprofFile`.
    fn skeleton_bytes(&self) -> usize;

    /// Returns the byte size of the evictable LRU
    /// object cache.
    fn cache_bytes(&self) -> usize;

    /// Live memory usage as a fraction of the budget. `0.0` when the budget is `0`
    /// (unlimited). Unlike a raw counter ratio, this includes the live offset-cache
    /// footprint (see [`memory_used`](Self::memory_used)), so eviction accounts for
    /// non-evictable offset-cache growth.
    fn memory_usage_ratio(&self) -> f64 {
        let budget = self.memory_budget();
        if budget == 0 {
            return 0.0;
        }
        self.memory_used() as f64 / budget as f64
    }

    /// Returns the percentage of attempted records
    /// successfully indexed (100.0 when the file is
    /// complete, < 100.0 for truncated/corrupt files).
    fn indexing_ratio(&self) -> f64;

    /// Returns `true` when every attempted record was
    /// successfully indexed.
    ///
    /// Uses integer comparison to avoid floating-point
    /// imprecision. Prefer this over
    /// `indexing_ratio() == 100.0`.
    fn is_fully_indexed(&self) -> bool;

    /// Returns non-fatal parse warnings collected
    /// during indexing.
    fn warnings(&self) -> &[String];

    /// Returns `true` if any non-fatal parse warning was collected during
    /// indexing. Orthogonal to [`is_fully_indexed`](Self::is_fully_indexed),
    /// which reports only the attempted-vs-indexed record count.
    fn has_warnings(&self) -> bool {
        !self.warnings().is_empty()
    }

    /// Returns a snapshot of warnings emitted at navigation time (cycles,
    /// truncated chains, budget pressure). Distinct from
    /// [`warnings`](Self::warnings), which returns parse-time warnings.
    ///
    /// Default: empty — implementors without a runtime channel opt out.
    fn runtime_warnings(&self) -> Vec<RuntimeWarning> {
        Vec::new()
    }

    /// Returns a monotonic counter bumped each time a new runtime warning is
    /// recorded. Cheap to poll from the TUI loop to detect new warnings
    /// without cloning the vector.
    ///
    /// Default: `0`.
    fn runtime_warning_seq(&self) -> u64 {
        0
    }

    /// Returns how many runtime warnings were dropped once the retention cap
    /// was reached.
    ///
    /// Default: `0`.
    fn runtime_warnings_suppressed(&self) -> u64 {
        0
    }
}

/// Composite trait providing full navigation access.
///
/// Consumed generically — `hprof-tui`'s `run_tui<E: NavigationEngine + Send + Sync + 'static>`
/// monomorphises over the concrete engine rather than boxing it. A consumer needing one facet
/// only (a non-interactive CLI, say) can depend on a single sub-trait instead.
pub trait NavigationEngine:
    ThreadNavigation + ObjectInspector + CollectionBrowser + EngineMetrics
{
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view_model::{FieldValue, LineNumber};

    struct DummyEngine;

    impl ThreadNavigation for DummyEngine {
        fn list_threads(&self) -> Vec<ThreadInfo> {
            vec![]
        }
        fn select_thread(&self, _thread_serial: u32) -> Option<ThreadInfo> {
            None
        }
        fn get_stack_frames(&self, _thread_serial: u32) -> Vec<FrameInfo> {
            vec![FrameInfo {
                frame_id: 1,
                method_name: "foo".to_string(),
                class_name: "Bar".to_string(),
                source_file: "Bar.java".to_string(),
                line: LineNumber::Line(42),
                has_variables: false,
            }]
        }
        fn get_local_variables(&self, _frame_id: u64) -> Vec<VariableInfo> {
            vec![VariableInfo {
                index: 0,
                value: FieldValue::Null,
            }]
        }
    }

    impl ObjectInspector for DummyEngine {
        fn expand_object(&self, _object_id: u64) -> Option<std::sync::Arc<[FieldInfo]>> {
            Some(std::sync::Arc::from(Vec::new()))
        }
        fn class_of_object(&self, _object_id: u64) -> Option<u64> {
            None
        }
        fn get_static_fields(&self, _class_object_id: u64) -> Vec<FieldInfo> {
            vec![]
        }
        fn resolve_string(&self, _object_id: u64) -> Option<String> {
            None
        }
    }

    impl CollectionBrowser for DummyEngine {
        fn get_page(
            &self,
            _collection_id: u64,
            _offset: usize,
            _limit: usize,
        ) -> Option<CollectionPage> {
            None
        }
    }

    impl EngineMetrics for DummyEngine {
        fn memory_used(&self) -> usize {
            0
        }
        /// `u64::MAX` — a huge but finite budget, not the `0` unlimited sentinel.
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
            &[]
        }
    }

    impl NavigationEngine for DummyEngine {}

    mod trait_defaults {
        //! The trait's *default* method bodies are part of the published contract:
        //! any implementor that does not override them gets exactly this behaviour.
        use super::*;

        /// An engine whose budget is zero — the sentinel for "unlimited".
        struct ZeroBudgetEngine;

        impl EngineMetrics for ZeroBudgetEngine {
            fn memory_used(&self) -> usize {
                1_000
            }
            /// `0` — the unlimited sentinel itself, not a huge finite budget.
            fn memory_budget(&self) -> u64 {
                0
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
                &[]
            }
        }

        /// An engine that reports parse warnings.
        struct WarningEngine(Vec<String>);

        impl EngineMetrics for WarningEngine {
            fn memory_used(&self) -> usize {
                512
            }
            fn memory_budget(&self) -> u64 {
                1_024
            }
            fn skeleton_bytes(&self) -> usize {
                0
            }
            fn cache_bytes(&self) -> usize {
                0
            }
            fn indexing_ratio(&self) -> f64 {
                50.0
            }
            fn is_fully_indexed(&self) -> bool {
                false
            }
            fn warnings(&self) -> &[String] {
                &self.0
            }
        }

        #[test]
        fn memory_usage_ratio_divides_used_by_budget() {
            assert_eq!(WarningEngine(vec![]).memory_usage_ratio(), 0.5);
        }

        #[test]
        fn memory_usage_ratio_is_zero_when_budget_is_zero() {
            assert_eq!(ZeroBudgetEngine.memory_usage_ratio(), 0.0);
        }

        /// An engine using more than its budget — the ratio is not clamped.
        struct OverBudgetEngine;

        impl EngineMetrics for OverBudgetEngine {
            fn memory_used(&self) -> usize {
                2_048
            }
            fn memory_budget(&self) -> u64 {
                1_024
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
                &[]
            }
        }

        #[test]
        fn memory_usage_ratio_exceeds_one_when_over_budget() {
            assert_eq!(OverBudgetEngine.memory_usage_ratio(), 2.0);
        }

        #[test]
        fn has_warnings_is_false_when_none() {
            assert!(!DummyEngine.has_warnings());
        }

        #[test]
        fn has_warnings_is_true_when_some() {
            assert!(WarningEngine(vec!["truncated record".to_string()]).has_warnings());
        }

        #[test]
        fn runtime_warning_defaults_are_empty() {
            assert!(DummyEngine.runtime_warnings().is_empty());
            assert_eq!(DummyEngine.runtime_warning_seq(), 0);
            assert_eq!(DummyEngine.runtime_warnings_suppressed(), 0);
        }

        #[test]
        fn collection_browser_walker_defaults_are_no_ops() {
            DummyEngine.spawn_walker(1);
            DummyEngine.cancel_walker(1);
            DummyEngine.drain_walkers();
            assert_eq!(DummyEngine.walker_progress(1), None);
        }
    }

    mod navigation_engine_trait {
        //! Validates that the `NavigationEngine` trait compiles and that `DummyEngine`
        //! covers all methods with coherent values.
        use super::*;

        #[test]
        fn navigation_engine_trait_compiles_with_all_methods() {
            let engine = DummyEngine;
            assert!(engine.warnings().is_empty());
            assert!(engine.list_threads().is_empty());
            assert!(engine.select_thread(0).is_none());
            assert_eq!(engine.get_stack_frames(0).len(), 1);
            assert_eq!(engine.get_local_variables(0).len(), 1);
            assert!(engine.expand_object(0).unwrap().is_empty());
            assert!(engine.class_of_object(0).is_none());
            assert!(engine.get_static_fields(0).is_empty());
            assert!(engine.get_page(0, 0, 10).is_none());
        }

        #[test]
        fn indexing_ratio_100_for_complete_file() {
            assert_eq!(DummyEngine.indexing_ratio(), 100.0);
        }

        #[test]
        fn is_fully_indexed_true_for_complete_file() {
            assert!(DummyEngine.is_fully_indexed());
        }

        #[test]
        fn skeleton_bytes_zero_for_dummy() {
            assert_eq!(DummyEngine.skeleton_bytes(), 0);
        }
    }
}
