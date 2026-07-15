//! Typed, non-fatal conditions detected while navigating the heap.
//!
//! Part of the engine contract: [`crate::EngineMetrics::runtime_warnings`] returns these.
//! Variants are typed — never free-form strings — so consumers can match instead of parse.
//!
//! Deduplication, capping and storage are the implementing engine's business, not the
//! contract's; see `hprof-engine`'s own `runtime_warning` module.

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_is_human_readable() {
        let w = RuntimeWarning::DegradedCollection {
            collection_id: 0x2a,
        };
        assert!(w.to_string().contains("0x2a"));
        assert!(w.to_string().contains("degraded"));
    }

    #[test]
    fn walker_terminated_and_memory_detection_variants_display() {
        let w = RuntimeWarning::WalkerTerminatedUnexpectedly {
            collection_id: 0x2a,
        };
        assert!(w.to_string().contains("0x2a"));
        assert!(w.to_string().contains("terminated"));

        let m = RuntimeWarning::MemoryDetectionFailed {
            fallback_bytes: 512,
        };
        assert!(m.to_string().contains("512"));
    }

    #[test]
    fn lost_instance_fields_display() {
        let w = RuntimeWarning::LostInstanceFields {
            class_object_id: 0x2a,
            field_type: 42,
        };
        assert!(w.to_string().contains("0x2a"));
        assert!(w.to_string().contains("42"));
        assert!(w.to_string().contains("dropped"));
    }
}
