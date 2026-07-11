//! Collection pagination: type dispatch and extractors.
//!
//! Resolves a page of entries from a Java collection
//! object by identifying its concrete type and delegating
//! to the appropriate extractor.

mod array;
mod background_walker;
mod chain_walker;
mod hashmap;
mod hashset;
mod helpers;
mod linkedlist;
mod skip_index;

use hprof_parser::RawInstance;

use crate::engine::CollectionPage;
use crate::hprof_accessor::HprofAccessor;
use crate::runtime_warning::{DegradedRegistry, RuntimeWarningLog};
use hashmap::MapKind;

pub(crate) use background_walker::{
    MAX_WALKERS, WalkMessage, WalkerHandle, walk_collection_background,
};
pub(crate) use skip_index::{SKIP_INTERVAL, SkipCheckpoint, SkipIndex};

/// Groups common pagination parameters to reduce
/// function argument count.
pub(crate) struct PaginationContext<'a> {
    pub(crate) offset: usize,
    pub(crate) limit: usize,
    pub(crate) skip_index: Option<&'a mut SkipIndex>,
    /// Object id of the collection being paginated. Carrier of the runtime
    /// warnings emitted by the extractors, and dedup key for them.
    pub(crate) collection_id: u64,
    /// Sink for navigation-time warnings. `None` in unit tests that ignore them.
    pub(crate) warnings: Option<&'a RuntimeWarningLog>,
    /// Registry of collections found to have corrupt (cyclic) metadata. `None`
    /// in unit tests that do not exercise degradation.
    pub(crate) degraded: Option<&'a DegradedRegistry>,
}

impl<'a> PaginationContext<'a> {
    pub(crate) fn new(offset: usize, limit: usize, skip_index: Option<&'a mut SkipIndex>) -> Self {
        Self {
            offset,
            limit,
            skip_index,
            collection_id: 0,
            warnings: None,
            degraded: None,
        }
    }

    /// Attaches the sink the extractors report chain truncation to.
    pub(crate) fn with_warnings(mut self, warnings: &'a RuntimeWarningLog) -> Self {
        self.warnings = Some(warnings);
        self
    }

    /// Attaches the degraded-collection registry.
    pub(crate) fn with_degraded(mut self, degraded: &'a DegradedRegistry) -> Self {
        self.degraded = Some(degraded);
        self
    }
}

/// Extractor function signature for collection types.
type ExtractorFn =
    fn(&dyn HprofAccessor, &RawInstance, PaginationContext<'_>) -> Option<CollectionPage>;

fn extract_array_list_with_si(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    array::extract_array_list(accessor, raw, ctx.offset, ctx.limit)
}

fn extract_standard_map(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    hashmap::extract_hash_map(accessor, raw, MapKind::Standard, ctx)
}

fn extract_concurrent_map(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    hashmap::extract_hash_map(accessor, raw, MapKind::Concurrent, ctx)
}

/// Maps collection package-qualified class names to their page extractor.
///
/// Extractors here are a subset of types recognised by
/// `collection_registry::is_collection`.
/// Types recognised by the registry but absent here are
/// detected for entry-count display but not yet paginated.
const COLLECTION_EXTRACTORS: &[(&str, ExtractorFn)] = &[
    ("java.util.ArrayList", extract_array_list_with_si),
    (
        "java.util.concurrent.CopyOnWriteArrayList",
        extract_array_list_with_si,
    ),
    ("java.util.Vector", extract_array_list_with_si),
    ("java.util.HashMap", extract_standard_map),
    ("java.util.LinkedHashMap", extract_standard_map),
    (
        "java.util.concurrent.ConcurrentHashMap",
        extract_concurrent_map,
    ),
    ("java.util.HashSet", hashset::extract_hash_set),
    ("java.util.LinkedHashSet", hashset::extract_hash_set),
    ("java.util.LinkedList", linkedlist::extract_linked_list),
];

/// Returns a page from the collection identified by
/// `collection_id`, or `None` if unsupported/not found.
pub(crate) fn get_page(
    accessor: &dyn HprofAccessor,
    collection_id: u64,
    mut ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    ctx.collection_id = collection_id;
    if let Some(reg) = ctx.degraded
        && reg.contains(collection_id)
    {
        ctx.skip_index = None;
    }
    let offset = ctx.offset;
    let limit = ctx.limit;

    // Try as Object[] or primitive[] first
    if let Some(page) = array::try_object_array(accessor, collection_id, offset, limit) {
        dbg_log!(
            "get_page(0x{:X}, {}, {}): \
             Object[] -> {} entries",
            collection_id,
            offset,
            limit,
            page.entries.len()
        );
        return Some(page);
    }
    if let Some(page) = array::try_prim_array(accessor, collection_id, offset, limit) {
        dbg_log!(
            "get_page(0x{:X}, {}, {}): \
             prim[] -> {} entries",
            collection_id,
            offset,
            limit,
            page.entries.len()
        );
        return Some(page);
    }

    // Resolve as instance and dispatch by class name
    let raw = match accessor.read_instance(collection_id) {
        Some(r) => r,
        None => {
            dbg_log!("get_page(0x{:X}): instance not found", collection_id);
            return None;
        }
    };
    let class_name = match accessor.class_name(raw.class_object_id) {
        Some(cn) => cn,
        None => {
            dbg_log!(
                "get_page(0x{:X}): class_name \
                     missing for class_obj=0x{:X}",
                collection_id,
                raw.class_object_id
            );
            return None;
        }
    };
    match_extractor(class_name, accessor, &raw, ctx)
}

fn match_extractor(
    class_name: &str,
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    for &(name, extractor) in COLLECTION_EXTRACTORS {
        if class_name == name {
            return extractor(accessor, raw, ctx);
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests;
