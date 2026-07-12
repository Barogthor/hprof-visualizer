//! Navigation Engine trait, `Engine::from_file()` factory, LRU cache,
//! `MemorySize` tracking, object resolution, and pagination logic.
//!
//! Public API surface:
//! - [`NavigationEngine`] — trait defining the high-level TUI API.
//! - [`Engine`] — concrete implementation constructed via [`Engine::from_file`].
//! - [`EngineConfig`] — memory-budget configuration for the engine.
//! - [`ThreadInfo`], [`ThreadState`], [`FrameInfo`], [`VariableInfo`], [`FieldInfo`],
//!   [`EntryInfo`] — view model types returned by the trait methods.

pub use hprof_api::{NullProgressObserver, ParseProgressObserver};
pub use hprof_parser::HprofError;

/// Debug log macro: routes to `tracing::debug!` when
/// `dev-profiling` feature is active, otherwise no-op.
#[cfg(feature = "dev-profiling")]
macro_rules! dbg_log {
    ($($arg:tt)*) => { tracing::debug!($($arg)*) };
}

#[cfg(not(feature = "dev-profiling"))]
macro_rules! dbg_log {
    ($($arg:tt)*) => {
        ()
    };
}

pub mod cache;
mod collection_registry;
mod engine;
mod engine_impl;
pub(crate) mod hprof_accessor;
mod mutex_ext;
mod pagination;
mod resolvers;
mod runtime_warning;

pub use engine::{
    CollectionBrowser, CollectionPage, EngineMetrics, EntryInfo, FieldInfo, FieldValue, FrameInfo,
    LineNumber, NavigationEngine, ObjectInspector, ThreadInfo, ThreadNavigation, ThreadState,
    VariableInfo,
};
pub use engine_impl::Engine;
pub use runtime_warning::RuntimeWarning;

/// Configuration for the navigation engine.
///
/// `budget_bytes`:
/// - `None` → auto-calculate at engine construction
///   (50% of total RAM via `sysinfo`)
/// - `Some(n)` → explicit override in bytes
///
/// A resolved budget of `0` means **unlimited**: no eviction and no walker
/// self-cancellation. Whether to reject/warn on an explicit `0` is a CLI
/// concern (CLI-05), out of scope here.
#[derive(Debug, Default)]
pub struct EngineConfig {
    /// Memory budget override in bytes.
    /// `None` means auto-calculate from system RAM.
    pub budget_bytes: Option<u64>,
    /// JDK thread-field vocabulary handed to the parser
    /// (PAR-09). Defaults to `name`/`holder` then `value`.
    ///
    /// Scope: this governs the parser's first-pass thread
    /// resolution only — the offset pre-cache and the
    /// `NoThreadFieldMatch` warning. It does **not** yet drive
    /// the names/states the engine displays: `thread_resolver`
    /// still reads `name`/`holder`/`value` directly, so a custom
    /// spec suppresses the warning without changing displayed
    /// thread names. Unifying the two is a follow-up engine story.
    pub thread_field_spec: hprof_parser::ThreadFieldSpec,
}

impl EngineConfig {
    /// Resolves the effective memory budget and any detection warning.
    ///
    /// Returns `budget_bytes` (no warning) if set, otherwise auto-calculates
    /// from system RAM. The optional [`RuntimeWarning`] is surfaced by the
    /// constructor once the warning store exists.
    pub fn effective_budget(&self) -> (u64, Option<crate::runtime_warning::RuntimeWarning>) {
        match self.budget_bytes {
            Some(b) => (b, None),
            None => cache::system_memory::auto_budget(),
        }
    }

    /// Returns the resolved [`MemoryBudget`] for the
    /// parser's chunked extraction.
    pub fn memory_budget(&self) -> hprof_api::MemoryBudget {
        hprof_api::MemoryBudget::Bytes(self.effective_budget().0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn minimal_hprof_bytes() -> Vec<u8> {
        let mut bytes = b"JAVA PROFILE 1.0.2\0".to_vec();
        bytes.extend_from_slice(&8u32.to_be_bytes()); // id_size
        bytes.extend_from_slice(&0u64.to_be_bytes()); // timestamp
        bytes
    }

    #[test]
    fn test_observer_captures_event_sequence() {
        use hprof_api::{ProgressEvent, TestObserver};

        let mut bytes = minimal_hprof_bytes();
        // STRING record (tag 0x01)
        bytes.push(0x01);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        let id_bytes = 1u64.to_be_bytes();
        let str_payload = b"hello";
        let len = id_bytes.len() + str_payload.len();
        bytes.extend_from_slice(&(len as u32).to_be_bytes());
        bytes.extend_from_slice(&id_bytes);
        bytes.extend_from_slice(str_payload);

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();

        let mut obs = TestObserver::default();
        let config = EngineConfig::default();
        let result = Engine::from_file_with_progress(tmp.path(), &config, &mut obs);
        assert!(result.is_ok());

        // Must have at least one BytesScanned event
        let scan_events: Vec<_> = obs
            .events
            .iter()
            .filter(|e| matches!(e, ProgressEvent::BytesScanned(_)))
            .collect();
        assert!(
            !scan_events.is_empty(),
            "expected at least one BytesScanned event"
        );

        // BytesScanned offsets must be monotonically
        // increasing
        let offsets: Vec<u64> = obs
            .events
            .iter()
            .filter_map(|e| match e {
                ProgressEvent::BytesScanned(pos) => Some(*pos),
                _ => None,
            })
            .collect();
        for w in offsets.windows(2) {
            assert!(
                w[1] > w[0],
                "BytesScanned not strictly increasing: {} <= {}",
                w[1],
                w[0]
            );
        }

        // Final BytesScanned should be total file size
        assert_eq!(
            *offsets.last().unwrap(),
            bytes.len() as u64,
            "final scan offset should equal file size"
        );

        // No segment events for a file without heap dumps
        let seg_events: Vec<_> = obs
            .events
            .iter()
            .filter(|e| matches!(e, ProgressEvent::SegmentCompleted { .. }))
            .collect();
        assert!(
            seg_events.is_empty(),
            "no segment events expected for a \
             heap-dump-free file"
        );
    }

    #[test]
    fn engine_config_default_has_no_budget_override() {
        let cfg = EngineConfig::default();
        assert!(cfg.budget_bytes.is_none());
    }

    #[test]
    fn engine_config_effective_budget_auto_calculates() {
        let cfg = EngineConfig::default();
        let (budget, _) = cfg.effective_budget();
        assert!(budget > 0);
    }

    #[test]
    fn engine_config_effective_budget_uses_override() {
        let cfg = EngineConfig {
            budget_bytes: Some(1_000_000),
            ..Default::default()
        };
        assert_eq!(cfg.effective_budget(), (1_000_000, None));
    }
}
