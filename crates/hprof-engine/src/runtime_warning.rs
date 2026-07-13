//! Deduplicated, capped storage for [`hprof_api::RuntimeWarning`], plus the
//! [`DegradedRegistry`] that feeds it.
//!
//! The contract (the enum itself) lives in `hprof-api`; this module owns the
//! engine-side policy: dedup, per-category caps, and the degraded-collection
//! set. Distinct from parse-time warnings (`EngineMetrics::warnings`).

use std::sync::Mutex;

use rustc_hash::FxHashSet;

use hprof_api::RuntimeWarning;

use crate::mutex_ext::MutexExt;

/// Maximum distinct runtime warnings retained *per category* (variant
/// discriminant) before further ones of that category are counted as suppressed.
/// Per-category — like the parser — so a flood of one kind (e.g. degraded
/// collections) can never crowd out the first of a different kind (e.g. lost
/// instance fields).
const MAX_RUNTIME_WARNINGS: usize = 100;

/// Number of [`RuntimeWarning`] variants; the width of the per-category counter.
/// Must stay in sync with the discriminants in [`dedup_key`].
const RUNTIME_WARNING_CATEGORIES: usize = 6;

/// Compile-time bound check on a dedup discriminant.
///
/// Used inside a `const { … }` block in every [`dedup_key`] arm, so adding a variant in
/// `hprof-api` without bumping [`RUNTIME_WARNING_CATEGORIES`] fails the build rather than
/// panicking on the first emission of that variant.
const fn category(id: u8) -> u8 {
    assert!((id as usize) < RUNTIME_WARNING_CATEGORIES);
    id
}

/// Deduplication key: `(variant discriminant, carrier id)`. Two warnings with the same key
/// are considered the same event.
///
/// Lives here, not on [`RuntimeWarning`]: dedup is the log's policy, not the contract's. The
/// `match` is exhaustive, so adding a variant in `hprof-api` breaks this build. Each
/// discriminant is also wrapped in a `const { category(N) }` check, so forgetting to bump
/// [`RUNTIME_WARNING_CATEGORIES`] for a new variant fails to compile too, instead of
/// panicking on `state.per_category[N]` at the first emission of that variant.
pub(crate) fn dedup_key(warning: &RuntimeWarning) -> (u8, u64) {
    match warning {
        RuntimeWarning::ChainShorterThanSize { collection_id, .. } => {
            (const { category(0) }, *collection_id)
        }
        RuntimeWarning::DegradedCollection { collection_id } => {
            (const { category(1) }, *collection_id)
        }
        RuntimeWarning::BudgetBelowSkeleton { .. } => (const { category(2) }, 0),
        RuntimeWarning::WalkerTerminatedUnexpectedly { collection_id } => {
            (const { category(3) }, *collection_id)
        }
        RuntimeWarning::MemoryDetectionFailed { .. } => (const { category(4) }, 0),
        RuntimeWarning::LostInstanceFields {
            class_object_id, ..
        } => (const { category(5) }, *class_object_id),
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
        let key = dedup_key(&warning);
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
        assert_eq!(dedup_key(&a), dedup_key(&b));
    }

    #[test]
    fn dedup_key_distinguishes_variants() {
        let chain = RuntimeWarning::ChainShorterThanSize {
            collection_id: 1,
            declared: 2,
            observed: 1,
        };
        let degraded = RuntimeWarning::DegradedCollection { collection_id: 1 };
        assert_ne!(dedup_key(&chain), dedup_key(&degraded));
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
    fn walker_terminated_and_memory_detection_variants_dedup() {
        // distinct discriminants from existing variants and from each other
        let w = RuntimeWarning::WalkerTerminatedUnexpectedly {
            collection_id: 0x2a,
        };
        let m = RuntimeWarning::MemoryDetectionFailed {
            fallback_bytes: 512,
        };
        let deg = RuntimeWarning::DegradedCollection {
            collection_id: 0x2a,
        };
        assert_ne!(dedup_key(&w), dedup_key(&deg));
        assert_ne!(dedup_key(&w), dedup_key(&m));
    }

    #[test]
    fn lost_instance_fields_dedup_by_class() {
        let w = RuntimeWarning::LostInstanceFields {
            class_object_id: 0x2a,
            field_type: 42,
        };

        // Dedup by class: same class, different type -> same key (one warning per class).
        let w2 = RuntimeWarning::LostInstanceFields {
            class_object_id: 0x2a,
            field_type: 7,
        };
        assert_eq!(dedup_key(&w), dedup_key(&w2));

        // Discriminant distinct from existing variants.
        let deg = RuntimeWarning::DegradedCollection {
            collection_id: 0x2a,
        };
        assert_ne!(dedup_key(&w), dedup_key(&deg));
    }

    #[test]
    fn dedup_set_stays_bounded_by_the_cap() {
        let log = RuntimeWarningLog::default();
        for id in 0..(MAX_RUNTIME_WARNINGS as u64 * 10) {
            log.push(RuntimeWarning::DegradedCollection { collection_id: id });
        }

        assert_eq!(log.inner.lock_or_recover().seen.len(), MAX_RUNTIME_WARNINGS);
    }

    /// The real guard against a variant/category-count mismatch is now the compile-time
    /// `category()` assertion inside every [`dedup_key`] arm — adding a variant without
    /// bumping [`RUNTIME_WARNING_CATEGORIES`] fails the build. This test is a belt-and-braces
    /// runtime confirmation, not the line of defence.
    #[test]
    fn dedup_key_discriminants_fit_the_category_count() {
        let all = [
            RuntimeWarning::ChainShorterThanSize {
                collection_id: 1,
                declared: 2,
                observed: 1,
            },
            RuntimeWarning::DegradedCollection { collection_id: 1 },
            RuntimeWarning::BudgetBelowSkeleton {
                budget: 1,
                skeleton: 2,
            },
            RuntimeWarning::WalkerTerminatedUnexpectedly { collection_id: 1 },
            RuntimeWarning::MemoryDetectionFailed { fallback_bytes: 1 },
            RuntimeWarning::LostInstanceFields {
                class_object_id: 1,
                field_type: 99,
            },
        ];
        for w in &all {
            assert!(
                (dedup_key(w).0 as usize) < RUNTIME_WARNING_CATEGORIES,
                "discriminant out of range for {w}"
            );
        }
    }

    /// The compile-time `category()` check catches a missing bump of
    /// [`RUNTIME_WARNING_CATEGORIES`], but not a reused discriminant — a copy-paste
    /// mistake in a new [`dedup_key`] arm that reuses an existing `category(N)` would
    /// compile fine and silently merge two variants' dedup keys and per-category caps.
    /// This test catches that: every variant's discriminant must be distinct and the
    /// set of discriminants must exactly cover `0..RUNTIME_WARNING_CATEGORIES`.
    #[test]
    fn dedup_key_discriminants_are_pairwise_distinct_and_exhaustive() {
        use std::collections::HashSet;

        let all = [
            RuntimeWarning::ChainShorterThanSize {
                collection_id: 1,
                declared: 2,
                observed: 1,
            },
            RuntimeWarning::DegradedCollection { collection_id: 1 },
            RuntimeWarning::BudgetBelowSkeleton {
                budget: 1,
                skeleton: 2,
            },
            RuntimeWarning::WalkerTerminatedUnexpectedly { collection_id: 1 },
            RuntimeWarning::MemoryDetectionFailed { fallback_bytes: 1 },
            RuntimeWarning::LostInstanceFields {
                class_object_id: 1,
                field_type: 99,
            },
        ];

        let discriminants: HashSet<u8> = all.iter().map(|w| dedup_key(w).0).collect();
        assert_eq!(
            discriminants.len(),
            all.len(),
            "two variants share a discriminant — their dedup keys and per-category \
             caps would silently merge"
        );
        assert_eq!(
            discriminants.len(),
            RUNTIME_WARNING_CATEGORIES,
            "discriminants must exactly cover 0..RUNTIME_WARNING_CATEGORIES"
        );
    }
}
