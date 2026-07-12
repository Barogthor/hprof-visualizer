//! Runtime warning channel: typed, deduplicated, capped warnings emitted by
//! the engine during navigation (cycles, truncated chains, budget pressure).
//!
//! Distinct from parse-time warnings (`EngineMetrics::warnings`). Variants are
//! typed — never free-form strings — so consumers can match instead of parse.

use std::sync::Mutex;

use rustc_hash::FxHashSet;

use crate::mutex_ext::MutexExt;

/// Maximum distinct runtime warnings retained *per category* (variant
/// discriminant) before further ones of that category are counted as suppressed.
/// Per-category — like the parser — so a flood of one kind (e.g. degraded
/// collections) can never crowd out the first of a different kind (e.g. lost
/// instance fields).
const MAX_RUNTIME_WARNINGS: usize = 100;

/// Number of [`RuntimeWarning`] variants; the width of the per-category counter.
/// Must stay in sync with the discriminants in [`RuntimeWarning::dedup_key`].
const RUNTIME_WARNING_CATEGORIES: usize = 6;

/// A non-fatal condition detected while navigating the heap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeWarning {
    /// A collection's real chain was shorter than its declared `size` field.
    ChainShorterThanSize {
        /// Object id of the collection.
        collection_id: u64,
        /// Entry count declared by the dump.
        declared: u64,
        /// Entries actually walked.
        observed: u64,
    },
    /// A collection was marked degraded (cycle in corrupt metadata); its
    /// pagination is disabled for the rest of the session.
    DegradedCollection {
        /// Object id of the degraded collection.
        collection_id: u64,
    },
    /// The memory budget is below the non-evictable skeleton floor; object
    /// cache churn is expected.
    BudgetBelowSkeleton {
        /// Configured budget in bytes.
        budget: u64,
        /// Skeleton size in bytes at construction.
        skeleton: usize,
    },
    /// A background walker's channel disconnected without a `Complete` message
    /// (the walker thread panicked or dropped its sender early).
    WalkerTerminatedUnexpectedly {
        /// Object id of the collection whose walker died.
        collection_id: u64,
    },
    /// Total physical memory detection returned 0 (containers, broken cgroups);
    /// the engine fell back to a fixed budget.
    MemoryDetectionFailed {
        /// The fallback budget in bytes that was used instead.
        fallback_bytes: u64,
    },
    /// Instance decoding halted at a field whose HPROF type code is
    /// unrecognized; this field and every field after it in the layout
    /// (possibly including a collection's `size`) are dropped from the result.
    LostInstanceFields {
        /// Class object id whose instance layout could not be fully decoded.
        class_object_id: u64,
        /// The unrecognized field type code that halted decoding.
        field_type: u8,
    },
}

impl RuntimeWarning {
    /// Deduplication key: `(variant discriminant, carrier id)`. Two warnings
    /// with the same key are considered the same event.
    fn dedup_key(&self) -> (u8, u64) {
        match self {
            RuntimeWarning::ChainShorterThanSize { collection_id, .. } => (0, *collection_id),
            RuntimeWarning::DegradedCollection { collection_id } => (1, *collection_id),
            RuntimeWarning::BudgetBelowSkeleton { .. } => (2, 0),
            RuntimeWarning::WalkerTerminatedUnexpectedly { collection_id } => (3, *collection_id),
            RuntimeWarning::MemoryDetectionFailed { .. } => (4, 0),
            RuntimeWarning::LostInstanceFields {
                class_object_id, ..
            } => (5, *class_object_id),
        }
    }
}

impl std::fmt::Display for RuntimeWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuntimeWarning::ChainShorterThanSize {
                collection_id,
                declared,
                observed,
            } => write!(
                f,
                "collection {collection_id:#x}: chain shorter than declared size \
                 (declared {declared}, observed {observed})"
            ),
            RuntimeWarning::DegradedCollection { collection_id } => write!(
                f,
                "collection {collection_id:#x}: degraded (cycle in corrupt \
                 metadata); pagination disabled"
            ),
            RuntimeWarning::BudgetBelowSkeleton { budget, skeleton } => write!(
                f,
                "memory budget ({budget} B) below skeleton floor ({skeleton} B); \
                 object cache churn expected"
            ),
            RuntimeWarning::WalkerTerminatedUnexpectedly { collection_id } => write!(
                f,
                "collection {collection_id:#x}: background walker terminated \
                 unexpectedly (no completion signal)"
            ),
            RuntimeWarning::MemoryDetectionFailed { fallback_bytes } => write!(
                f,
                "system memory detection failed; using fallback budget \
                 ({fallback_bytes} B)"
            ),
            RuntimeWarning::LostInstanceFields {
                class_object_id,
                field_type,
            } => write!(
                f,
                "class {class_object_id:#x}: unknown field type {field_type}; \
                 this and following instance fields dropped"
            ),
        }
    }
}

/// Deduplicated, capped log of runtime warnings with a monotonic sequence
/// counter for cheap polling.
#[derive(Default)]
pub(crate) struct RuntimeWarningLog {
    inner: Mutex<RuntimeWarningState>,
}

#[derive(Default)]
struct RuntimeWarningState {
    warnings: Vec<RuntimeWarning>,
    seen: FxHashSet<(u8, u64)>,
    /// Count of stored warnings per category (variant discriminant), so the cap
    /// is enforced per category rather than across the whole log.
    per_category: [usize; RUNTIME_WARNING_CATEGORIES],
    suppressed: u64,
}

impl RuntimeWarningLog {
    /// Records `warning` unless its carrier was already recorded, or its
    /// category's cap is reached — in which case it is counted as suppressed.
    ///
    /// The dedup lookup precedes the cap check so a repeated event never
    /// inflates the suppressed count. The cap is enforced *per category* so a
    /// flood of one variant cannot hide the first of another. Keys enter `seen`
    /// only alongside a stored warning, keeping it bounded by
    /// `RUNTIME_WARNING_CATEGORIES * MAX_RUNTIME_WARNINGS`.
    pub(crate) fn push(&self, warning: RuntimeWarning) {
        let key = warning.dedup_key();
        let category = key.0 as usize;
        let mut state = self.inner.lock_or_recover();
        if state.seen.contains(&key) {
            return;
        }
        if state.per_category[category] >= MAX_RUNTIME_WARNINGS {
            state.suppressed += 1;
            return;
        }
        state.seen.insert(key);
        state.per_category[category] += 1;
        state.warnings.push(warning);
    }

    /// Returns a clone of the recorded warnings.
    pub(crate) fn snapshot(&self) -> Vec<RuntimeWarning> {
        self.inner.lock_or_recover().warnings.clone()
    }

    /// Returns the count of distinct warnings recorded so far. Increases only
    /// when a new warning is stored — cheap for a TUI poll loop.
    pub(crate) fn seq(&self) -> u64 {
        self.inner.lock_or_recover().warnings.len() as u64
    }

    /// Returns the number of suppressed emission *attempts* after the cap was
    /// hit — not the number of distinct dropped warnings. A carrier ranked past
    /// the cap never enters `seen`, so every re-emission of it (e.g. one per
    /// page browsed) bumps this again. Tracking distinct dropped carriers would
    /// need a second unbounded set, reintroducing the unbounded-memory problem
    /// the capped `seen` set exists to avoid.
    pub(crate) fn suppressed(&self) -> u64 {
        self.inner.lock_or_recover().suppressed
    }
}

/// Maximum degraded-collection ids retained before further ones are treated as
/// already-known (bounds memory for pathological dumps).
const MAX_DEGRADED: usize = 1024;

/// Session-scoped set of collection ids whose metadata is corrupt (a cycle was
/// found). Lives outside the skip-index LRU: a degraded flag on an evictable
/// entry would be lost on eviction and the collection would be rebuilt, re-cycled,
/// and re-degraded in a loop.
#[derive(Default)]
pub(crate) struct DegradedRegistry {
    inner: Mutex<FxHashSet<u64>>,
}

impl DegradedRegistry {
    /// Marks `id` degraded. Returns `true` the first time `id` is added (so the
    /// caller emits the warning once); `false` if already present.
    ///
    /// At capacity (`len() >= MAX_DEGRADED`), returns `false` WITHOUT recording
    /// `id`: it is not remembered, so `contains` reports `false` for it, and a
    /// distinct degraded collection past the 1024th in one session is
    /// re-detected and re-degraded on every visit, never warned about.
    pub(crate) fn mark(&self, id: u64) -> bool {
        let mut set = self.inner.lock_or_recover();
        if set.contains(&id) {
            return false;
        }
        if set.len() >= MAX_DEGRADED {
            return false;
        }
        set.insert(id);
        true
    }

    /// Returns `true` if `id` is degraded.
    pub(crate) fn contains(&self, id: u64) -> bool {
        self.inner.lock_or_recover().contains(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn degraded_registry_first_mark_returns_true() {
        let reg = DegradedRegistry::default();
        assert!(reg.mark(1));
        assert!(!reg.mark(1));
        assert!(reg.contains(1));
        assert!(!reg.contains(2));
    }

    #[test]
    fn display_is_human_readable() {
        let w = RuntimeWarning::DegradedCollection {
            collection_id: 0x2a,
        };
        assert!(w.to_string().contains("0x2a"));
        assert!(w.to_string().contains("degraded"));
    }

    #[test]
    fn dedup_key_ignores_non_carrier_fields() {
        let a = RuntimeWarning::ChainShorterThanSize {
            collection_id: 7,
            declared: 10,
            observed: 6,
        };
        let b = RuntimeWarning::ChainShorterThanSize {
            collection_id: 7,
            declared: 10,
            observed: 3,
        };
        assert_eq!(a.dedup_key(), b.dedup_key());
    }

    #[test]
    fn dedup_key_distinguishes_variants() {
        let chain = RuntimeWarning::ChainShorterThanSize {
            collection_id: 1,
            declared: 2,
            observed: 1,
        };
        let degraded = RuntimeWarning::DegradedCollection { collection_id: 1 };
        assert_ne!(chain.dedup_key(), degraded.dedup_key());
    }

    #[test]
    fn push_dedups_by_carrier_and_bumps_seq_once() {
        let log = RuntimeWarningLog::default();
        log.push(RuntimeWarning::DegradedCollection { collection_id: 7 });
        log.push(RuntimeWarning::DegradedCollection { collection_id: 7 });

        assert_eq!(log.snapshot().len(), 1);
        assert_eq!(log.seq(), 1);
        assert_eq!(log.suppressed(), 0);
    }

    #[test]
    fn push_records_distinct_carriers() {
        let log = RuntimeWarningLog::default();
        log.push(RuntimeWarning::DegradedCollection { collection_id: 1 });
        log.push(RuntimeWarning::DegradedCollection { collection_id: 2 });

        assert_eq!(log.snapshot().len(), 2);
        assert_eq!(log.seq(), 2);
    }

    #[test]
    fn push_caps_at_max_and_counts_suppressed() {
        let log = RuntimeWarningLog::default();
        for id in 0..(MAX_RUNTIME_WARNINGS as u64 + 5) {
            log.push(RuntimeWarning::DegradedCollection { collection_id: id });
        }

        assert_eq!(log.snapshot().len(), MAX_RUNTIME_WARNINGS);
        assert_eq!(log.seq(), MAX_RUNTIME_WARNINGS as u64);
        assert_eq!(log.suppressed(), 5);
    }

    #[test]
    fn duplicate_after_cap_is_not_counted_as_suppressed() {
        let log = RuntimeWarningLog::default();
        for id in 0..(MAX_RUNTIME_WARNINGS as u64) {
            log.push(RuntimeWarning::DegradedCollection { collection_id: id });
        }
        log.push(RuntimeWarning::DegradedCollection { collection_id: 0 });

        assert_eq!(log.suppressed(), 0);
        assert_eq!(log.snapshot().len(), MAX_RUNTIME_WARNINGS);
    }

    #[test]
    fn cap_is_per_category_not_global() {
        // MAJ-6: saturating one category must not crowd out a different one.
        let log = RuntimeWarningLog::default();
        for id in 0..(MAX_RUNTIME_WARNINGS as u64 + 5) {
            log.push(RuntimeWarning::DegradedCollection { collection_id: id });
        }
        log.push(RuntimeWarning::MemoryDetectionFailed { fallback_bytes: 42 });

        assert!(
            log.snapshot()
                .iter()
                .any(|w| matches!(w, RuntimeWarning::MemoryDetectionFailed { .. })),
            "a saturated category must not hide a distinct one"
        );
    }

    #[test]
    fn walker_terminated_and_memory_detection_variants_display_and_dedup() {
        let w = RuntimeWarning::WalkerTerminatedUnexpectedly {
            collection_id: 0x2a,
        };
        assert!(w.to_string().contains("0x2a"));
        assert!(w.to_string().contains("terminated"));

        let m = RuntimeWarning::MemoryDetectionFailed {
            fallback_bytes: 512,
        };
        assert!(m.to_string().contains("512"));

        // distinct discriminants from existing variants and from each other
        let deg = RuntimeWarning::DegradedCollection {
            collection_id: 0x2a,
        };
        assert_ne!(w.dedup_key(), deg.dedup_key());
        assert_ne!(w.dedup_key(), m.dedup_key());
    }

    #[test]
    fn lost_instance_fields_display_and_dedup_by_class() {
        let w = RuntimeWarning::LostInstanceFields {
            class_object_id: 0x2a,
            field_type: 42,
        };
        assert!(w.to_string().contains("0x2a"));
        assert!(w.to_string().contains("42"));
        assert!(w.to_string().contains("dropped"));

        // Dedup by class: same class, different type -> same key (one warning per class).
        let w2 = RuntimeWarning::LostInstanceFields {
            class_object_id: 0x2a,
            field_type: 7,
        };
        assert_eq!(w.dedup_key(), w2.dedup_key());

        // Discriminant distinct from existing variants.
        let deg = RuntimeWarning::DegradedCollection {
            collection_id: 0x2a,
        };
        assert_ne!(w.dedup_key(), deg.dedup_key());
    }

    #[test]
    fn dedup_set_stays_bounded_by_the_cap() {
        let log = RuntimeWarningLog::default();
        for id in 0..(MAX_RUNTIME_WARNINGS as u64 * 10) {
            log.push(RuntimeWarning::DegradedCollection { collection_id: id });
        }

        assert_eq!(log.inner.lock_or_recover().seen.len(), MAX_RUNTIME_WARNINGS);
    }
}
