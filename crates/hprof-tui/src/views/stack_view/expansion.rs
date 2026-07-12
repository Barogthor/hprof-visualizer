//! Expansion lifecycle state for the stack view.
//!
//! [`ExpansionRegistry`] owns all object expansion data (phases,
//! decoded fields, errors) and collection pagination state,
//! decoupled from cursor and frame logic.

use std::collections::HashMap;

use hprof_engine::FieldInfo;

use super::gen_map::{GenMap, GenSet};
use super::types::{ChunkState, CollectionChunks, ExpansionPhase, NavigationPath};

/// Holds expansion state for all objects in the stack view.
///
/// Every field that feeds `flat_items` is a [`GenMap`]/[`GenSet`] whose mutators
/// bump a private generation. [`generation`](ExpansionRegistry::generation) sums
/// them so a memoized `flat_items` is invalidated by any mutation. Read access
/// stays ergonomic (via `Deref`), so the many read/test call sites are
/// unaffected; only the mutation surface is gated.
///
/// Contract: never reassign or `mem::swap` these [`GenMap`]/[`GenSet`] fields —
/// that resets the generation counter and can serve a stale memoized
/// `flat_items`. Mutate only through their bumping methods.
pub struct ExpansionRegistry {
    /// UI expansion phase keyed by `NavigationPath`.
    pub(crate) expansion_phases: GenMap<NavigationPath, ExpansionPhase>,
    /// Decoded instance fields keyed by `object_id` — shared
    /// data cache.
    pub(crate) object_fields: GenMap<u64, Vec<FieldInfo>>,
    /// Decoded static fields keyed by `object_id` — shared
    /// data cache.
    pub(crate) object_static_fields: GenMap<u64, Vec<FieldInfo>>,
    /// Expansion errors keyed by `object_id`.
    pub(crate) object_errors: GenMap<u64, String>,
    /// Collection pagination state keyed by `collection_id`
    /// — shared data cache.
    pub(crate) collection_chunks: GenMap<u64, CollectionChunks>,
    /// Tracks which `[static fields]` sections are expanded.
    /// Absent = collapsed (default). Keyed by parent object path.
    pub(crate) static_section_expanded: GenSet<NavigationPath>,
    /// Reverse map: `object_id → NavigationPath`.
    /// Used to clean `static_section_expanded` on LRU eviction
    /// (`collapse_all_for_object`) where only `object_id` is known. Not read by
    /// `flat_items`, so it is a plain map (no generation tracking needed).
    pub(crate) object_nav_path: HashMap<u64, NavigationPath>,
}

impl ExpansionRegistry {
    /// Creates a new empty registry.
    pub fn new() -> Self {
        Self {
            expansion_phases: GenMap::new(),
            object_fields: GenMap::new(),
            object_static_fields: GenMap::new(),
            object_errors: GenMap::new(),
            collection_chunks: GenMap::new(),
            static_section_expanded: GenSet::new(),
            object_nav_path: HashMap::new(),
        }
    }

    /// Summed mutation generation across every field that feeds `flat_items`.
    ///
    /// Each sub-counter is monotonic, so the sum strictly increases on any
    /// mutation. Callers memoize `flat_items` keyed on this value; a change
    /// guarantees the cache is recomputed. There is no naked bump: the counters
    /// live inside the [`GenMap`]/[`GenSet`] wrappers, so every mutation path is
    /// compiler-forced through a bumping method.
    pub(crate) fn generation(&self) -> u64 {
        self.expansion_phases
            .generation()
            .wrapping_add(self.object_fields.generation())
            .wrapping_add(self.object_static_fields.generation())
            .wrapping_add(self.object_errors.generation())
            .wrapping_add(self.collection_chunks.generation())
            .wrapping_add(self.static_section_expanded.generation())
    }

    /// Stores the paginated chunks for collection `cid`, invalidating memoized
    /// views (via the [`GenMap`] bump).
    pub(crate) fn insert_collection_chunk(&mut self, cid: u64, chunks: CollectionChunks) {
        self.collection_chunks.insert(cid, chunks);
    }

    /// Drops the chunks for collection `cid`, invalidating memoized views (via
    /// the [`GenMap`] bump).
    pub(crate) fn remove_collection_chunk(&mut self, cid: u64) {
        self.collection_chunks.remove(&cid);
    }

    /// Returns the expansion phase for the given path
    /// (defaults to `Collapsed`).
    pub(crate) fn expansion_state(&self, path: &NavigationPath) -> ExpansionPhase {
        self.expansion_phases
            .get(path)
            .cloned()
            .unwrap_or(ExpansionPhase::Collapsed)
    }

    /// Marks a path expansion as complete with decoded fields.
    ///
    /// Also stores instance fields by `object_id` for rendering.
    /// Static fields are stored separately via
    /// `set_static_fields`.
    pub fn set_expansion_done(
        &mut self,
        path: &NavigationPath,
        object_id: u64,
        fields: Vec<FieldInfo>,
    ) {
        self.object_fields.insert(object_id, fields);
        self.expansion_phases
            .insert(path.clone(), ExpansionPhase::Expanded);
        self.object_nav_path.insert(object_id, path.clone());
    }

    /// Collapses at a path and all descendant paths.
    ///
    /// Removes the target path and every path whose segments
    /// start with the target's segments from `expansion_phases`.
    /// Data cache cleanup is deferred to LRU eviction.
    pub fn collapse_at_path(&mut self, path: &NavigationPath) {
        let target_segs = path.segments();
        let target_len = target_segs.len();
        self.expansion_phases.retain(|p, _| {
            let segs = p.segments();
            if segs.len() < target_len {
                return true;
            }
            segs[..target_len] != *target_segs
        });
        self.static_section_expanded.retain(|p| {
            let segs = p.segments();
            if segs.len() < target_len {
                return true;
            }
            segs[..target_len] != *target_segs
        });
        self.object_nav_path.retain(|_, p| {
            let segs = p.segments();
            if segs.len() < target_len {
                return true;
            }
            segs[..target_len] != *target_segs
        });
    }

    /// Clears data caches for a given `object_id`.
    ///
    /// Removes instance fields, static fields, and errors.
    /// Does not touch `expansion_phases` — orphaned phases
    /// are harmless since they are gated by `object_fields`
    /// presence in the renderer.
    /// Also removes the `static_section_expanded` entry so
    /// the section is collapsed-by-default on data reload.
    pub fn collapse_all_for_object(&mut self, object_id: u64) {
        self.object_fields.remove(&object_id);
        self.object_static_fields.remove(&object_id);
        self.object_errors.remove(&object_id);
        if let Some(path) = self.object_nav_path.remove(&object_id) {
            self.static_section_expanded.remove(&path);
        }
    }

    /// Derives an `object_id → ExpansionPhase` map from data
    /// caches and `expansion_phases`.
    ///
    /// Temporary compatibility bridge for `tree_render` which
    /// still looks up phases by `object_id`.
    ///
    /// - `object_errors` keys → `Failed`
    /// - `object_fields` keys → `Expanded`
    /// - Remaining entries are inferred as `Collapsed` by the
    ///   renderer's default.
    pub(crate) fn derive_object_phases(&self) -> HashMap<u64, ExpansionPhase> {
        let mut map = HashMap::new();
        for &oid in self.object_fields.keys() {
            map.insert(oid, ExpansionPhase::Expanded);
        }
        for &oid in self.object_errors.keys() {
            map.insert(oid, ExpansionPhase::Failed);
        }
        map
    }

    /// Toggles the `[static fields]` section for a path.
    ///
    /// Returns `true` if now expanded, `false` if now collapsed.
    pub fn toggle_static_section(&mut self, path: &NavigationPath) -> bool {
        if self.static_section_expanded.remove(path) {
            false
        } else {
            self.static_section_expanded.insert(path.clone());
            true
        }
    }

    /// Returns whether the `[static fields]` section at
    /// `path` is expanded (`false` by default).
    pub fn is_static_section_expanded(&self, path: &NavigationPath) -> bool {
        self.static_section_expanded.contains(path)
    }

    /// Returns the [`ChunkState`] for a specific chunk.
    pub fn chunk_state(&self, collection_id: u64, chunk_offset: usize) -> Option<&ChunkState> {
        self.collection_chunks
            .get(&collection_id)?
            .chunk_pages
            .get(&chunk_offset)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const CID: u64 = 42;

    fn empty_chunks() -> CollectionChunks {
        CollectionChunks {
            total_count: 0,
            eager_page: None,
            chunk_pages: HashMap::new(),
        }
    }

    #[test]
    fn insert_collection_chunk_bumps_generation() {
        let mut reg = ExpansionRegistry::new();
        let g0 = reg.generation();
        reg.insert_collection_chunk(CID, empty_chunks());
        assert!(reg.generation() > g0, "every mutation must bump generation");
    }

    #[test]
    fn collapse_via_registry_method_bumps_generation() {
        let mut reg = ExpansionRegistry::new();
        reg.insert_collection_chunk(CID, empty_chunks());
        let g0 = reg.generation();
        reg.remove_collection_chunk(CID);
        assert!(reg.generation() > g0, "every mutation must bump generation");
    }

    #[test]
    fn expansion_phase_and_static_section_mutations_bump_generation() {
        let mut reg = ExpansionRegistry::new();
        let path = NavigationPath::from_segments(Vec::new());
        let g0 = reg.generation();
        reg.expansion_phases
            .insert(path.clone(), ExpansionPhase::Expanded);
        let g1 = reg.generation();
        assert!(g1 > g0, "expansion_phases insert must bump");
        reg.toggle_static_section(&path);
        assert!(reg.generation() > g1, "static section toggle must bump");
    }
}
