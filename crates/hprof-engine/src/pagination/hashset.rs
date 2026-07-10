//! HashSet and LinkedHashSet pagination extractors.

use hprof_parser::RawInstance;

use super::PaginationContext;
use super::hashmap::{MapKind, extract_hash_map};
use crate::engine::{CollectionPage, EntryInfo, FieldValue};
use crate::hprof_accessor::HprofAccessor;
use crate::resolvers::{decode_fields, extract_obj_ref_id};

/// HashSet delegates to its backing HashMap `map` field.
pub(super) fn extract_hash_set(
    accessor: &dyn HprofAccessor,
    raw: &RawInstance,
    ctx: PaginationContext<'_>,
) -> Option<CollectionPage> {
    let offset = ctx.offset;
    let limit = ctx.limit;
    let collection_id = ctx.collection_id;
    let warnings = ctx.warnings;
    let degraded = ctx.degraded;
    let skip_index = ctx.skip_index;
    let fields = decode_fields(raw, accessor);

    let map_id = extract_obj_ref_id(&fields, "map").filter(|id| *id != 0)?;

    let map_raw = accessor.read_instance(map_id)?;
    let page = extract_hash_map(
        accessor,
        &map_raw,
        MapKind::Standard,
        PaginationContext {
            offset,
            limit,
            skip_index,
            collection_id,
            warnings,
            degraded,
        },
    )?;

    // Convert map entries to set entries (keys only)
    let entries = page
        .entries
        .into_iter()
        .map(|e| EntryInfo {
            index: e.index,
            key: None,
            value: e.key.unwrap_or(FieldValue::Null),
        })
        .collect();

    Some(CollectionPage {
        entries,
        total_count: page.total_count,
        offset: page.offset,
        has_more: page.has_more,
    })
}
