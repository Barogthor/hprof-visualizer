//! Concrete `Engine` implementation of [`NavigationEngine`].
//!
//! Wraps an [`hprof_parser::HprofFile`] and exposes the high-level
//! navigation API. Parser internals are fully encapsulated — callers only
//! depend on `hprof-engine`.

pub(crate) mod object_metadata;
mod thread_resolver;
use thread_resolver::ThreadMetadata;
#[cfg(test)]
pub(crate) use thread_resolver::thread_state_from_status;

#[cfg(test)]
pub(crate) use object_metadata::truncate_inline;
pub(crate) use object_metadata::{
    collection_entry_count, decode_prim_array_as_string, field_byte_size, prim_array_type_name,
    resolve_object_metadata,
};

mod collection_browser;
mod metrics;
mod object_inspector;
mod skip_index_cache;
mod thread_nav;

use std::collections::HashMap as StdHashMap;
use std::sync::Mutex;

use rustc_hash::FxHashMap;
use std::path::Path;
use std::sync::Arc;

use hprof_api::{NullProgressObserver, ParseProgressObserver, ProgressNotifier};
use hprof_parser::{HprofFile, IdSize, RawInstance, StaticValue};

use crate::{
    EngineConfig, HprofError,
    engine::{FieldInfo, FieldValue, NavigationEngine, ThreadState},
    mutex_ext::MutexExt,
};

/// Navigation engine backed by a memory-mapped hprof file.
///
/// Constructed via [`Engine::from_file`]. Implements [`NavigationEngine`]
/// so the TUI frontend does not need to know about parser internals.
pub struct Engine {
    pub(super) hfile: Arc<HprofFile>,
    /// Pre-resolved thread metadata (serial → name + state).
    /// Built once at construction to avoid repeated heap scans.
    thread_cache: FxHashMap<u32, ThreadMetadata>,
    /// Tracks total heap memory consumed by parsed/cached data.
    pub(super) memory_counter: Arc<crate::cache::MemoryCounter>,
    /// LRU cache for expanded object fields.
    pub(super) object_cache: crate::cache::ObjectCache,
    /// Skip-indexes for variable-size collection pagination.
    /// Lazily created when `offset > 0` is requested.
    pub(super) skip_indexes: skip_index_cache::SkipIndexCache,
    /// Active background walkers keyed by collection ID.
    pub(super) walkers: Mutex<StdHashMap<u64, crate::pagination::WalkerHandle>>,
    /// On-demand cache for resolved hprof string refs.
    /// Bounded by distinct string IDs (typically < 200 KB).
    /// Each insert is credited to `memory_counter` (D4.4).
    pub(super) string_cache: Mutex<FxHashMap<u64, Arc<str>>>,
    /// Warnings emitted during navigation (deduped, capped). Populated by
    /// pagination and cache paths in later lots.
    pub(super) runtime_warnings: crate::runtime_warning::RuntimeWarningLog,
    /// Session-scoped set of collections with corrupt (cyclic) metadata,
    /// found on a resumed walk (D3). Consulted by `get_page` (paginate
    /// without a skip-index) and `spawn_walker` (refuse to walk).
    pub(super) degraded: crate::runtime_warning::DegradedRegistry,
}

impl Engine {
    /// Opens `path`, runs the first-pass indexer, and returns a ready-to-use
    /// engine.
    ///
    /// ## Errors
    /// - [`HprofError::MmapFailed`] — file not found or OS mapping failed.
    /// - [`HprofError::UnsupportedVersion`] — unrecognised version string.
    /// - [`HprofError::TruncatedRecord`] — file header is truncated.
    pub fn from_file(path: &Path, config: &EngineConfig) -> Result<Self, HprofError> {
        let mut null_obs = NullProgressObserver;
        let hfile = Arc::new(HprofFile::from_path_with_progress(
            path,
            &mut null_obs,
            config.memory_budget(),
        )?);
        let mut notifier = ProgressNotifier::new(&mut null_obs);
        let thread_cache = Self::build_thread_cache(&hfile, &mut notifier);
        let (budget, detect_warn) = config.effective_budget();
        let counter = Arc::new(crate::cache::MemoryCounter::new(budget));
        let skeleton = Self::seed_counter(&counter, &hfile, &thread_cache);
        let skip_indexes = skip_index_cache::SkipIndexCache::new(Arc::clone(&counter));
        let engine = Self {
            hfile,
            thread_cache,
            memory_counter: counter,
            object_cache: crate::cache::ObjectCache::new(),
            skip_indexes,
            walkers: Mutex::new(StdHashMap::new()),
            string_cache: Mutex::new(FxHashMap::default()),
            runtime_warnings: crate::runtime_warning::RuntimeWarningLog::default(),
            degraded: crate::runtime_warning::DegradedRegistry::default(),
        };
        engine.warn_if_budget_below_skeleton(budget, skeleton);
        if let Some(w) = detect_warn {
            engine.runtime_warnings.push(w);
        }
        Ok(engine)
    }

    /// Opens `path`, runs the first-pass indexer with
    /// progress reporting, and returns a ready-to-use
    /// engine.
    ///
    /// The observer receives scan, segment, and name
    /// resolution progress signals.
    ///
    /// ## Errors
    /// See [`Engine::from_file`].
    pub fn from_file_with_progress(
        path: &Path,
        config: &EngineConfig,
        observer: &mut dyn ParseProgressObserver,
    ) -> Result<Self, HprofError> {
        let hfile = Arc::new(HprofFile::from_path_with_progress(
            path,
            observer,
            config.memory_budget(),
        )?);
        let mut notifier = ProgressNotifier::new(observer);
        let thread_cache = Self::build_thread_cache(&hfile, &mut notifier);
        let (budget, detect_warn) = config.effective_budget();
        let counter = Arc::new(crate::cache::MemoryCounter::new(budget));
        let skeleton = Self::seed_counter(&counter, &hfile, &thread_cache);
        let skip_indexes = skip_index_cache::SkipIndexCache::new(Arc::clone(&counter));
        let engine = Self {
            hfile,
            thread_cache,
            memory_counter: counter,
            object_cache: crate::cache::ObjectCache::new(),
            skip_indexes,
            walkers: Mutex::new(StdHashMap::new()),
            string_cache: Mutex::new(FxHashMap::default()),
            runtime_warnings: crate::runtime_warning::RuntimeWarningLog::default(),
            degraded: crate::runtime_warning::DegradedRegistry::default(),
        };
        engine.warn_if_budget_below_skeleton(budget, skeleton);
        if let Some(w) = detect_warn {
            engine.runtime_warnings.push(w);
        }
        Ok(engine)
    }

    /// Returns the identifier size used in this heap dump.
    fn id_size(&self) -> IdSize {
        self.hfile.id_size()
    }

    /// Computes initial memory usage from PreciseIndex +
    /// thread_cache at construction time.
    fn initial_memory(hfile: &HprofFile, thread_cache: &FxHashMap<u32, ThreadMetadata>) -> usize {
        use hprof_api::MemorySize;
        let index_size = HprofAccessor::index_memory_size(hfile);
        let cache_size: usize = thread_cache.values().map(|tm| tm.memory_size()).sum();
        let cache_overhead =
            hprof_api::fxhashmap_memory_size::<u32, ThreadMetadata>(thread_cache.capacity());
        index_size + cache_size + cache_overhead
    }

    /// Seeds `counter` with the non-offset skeleton so that
    /// `memory_used() == initial_memory(..)` at construction, while leaving the
    /// offset-cache footprint to be measured live (see [`crate::engine::EngineMetrics
    /// ::memory_used`]). Returns the skeleton size so callers can run the ENG-20
    /// budget check without recomputing it.
    ///
    /// `memory_used()` = `counter.current() + live_offset_footprint`. Seeding with
    /// `skeleton - offset_at_start` (instead of the full `skeleton`) means the live
    /// offset term added back in `memory_used()` exactly cancels, so the sum equals
    /// `skeleton` at construction — no double count, no undercount.
    fn seed_counter(
        counter: &crate::cache::MemoryCounter,
        hfile: &HprofFile,
        thread_cache: &FxHashMap<u32, ThreadMetadata>,
    ) -> usize {
        let skeleton = Self::initial_memory(hfile, thread_cache);
        let offset_at_start =
            hprof_api::fxhashmap_memory_size::<u64, u64>(hfile.index.offset_capacity());
        counter.add(skeleton.saturating_sub(offset_at_start));
        skeleton
    }

    /// ENG-20: warns once if `budget` is already filled past `EVICTION_TARGET` by
    /// the non-evictable `skeleton` alone — cache churn is expected from the
    /// first `expand_object` call. `budget == 0` means unlimited (D7) and must
    /// never warn.
    fn warn_if_budget_below_skeleton(&self, budget: u64, skeleton: usize) {
        if budget > 0 && skeleton as f64 >= budget as f64 * crate::cache::lru::EVICTION_TARGET {
            self.runtime_warnings.push(
                crate::runtime_warning::RuntimeWarning::BudgetBelowSkeleton { budget, skeleton },
            );
        }
    }

    /// Reads an instance by offset if available, falling back to
    /// `find_instance`.
    pub(super) fn read_instance(hfile: &HprofFile, obj_id: u64) -> Option<RawInstance> {
        if let Some(off) = hfile.index.get_offset(obj_id)
            && let Some(raw) = hfile.read_instance_at_offset(off)
        {
            return Some(raw);
        }
        if let Some((raw, offset)) = hfile.find_instance(obj_id) {
            hfile.index.insert_offset(obj_id, offset);
            return Some(raw);
        }
        None
    }
}

impl Engine {
    /// Resolves display metadata for an object reference.
    pub(super) fn enrich_object_ref_parts(
        &self,
        object_id: u64,
    ) -> (String, Option<u64>, Option<String>) {
        let meta = resolve_object_metadata(self, object_id);
        (meta.class_name, meta.entry_count, meta.inline_value)
    }

    pub(super) fn static_value_to_field_value(&self, value: &StaticValue) -> FieldValue {
        match value {
            StaticValue::ObjectRef(id) => {
                if *id == 0 {
                    FieldValue::Null
                } else {
                    let (class_name, entry_count, inline_value) = self.enrich_object_ref_parts(*id);
                    FieldValue::ObjectRef {
                        id: *id,
                        class_name,
                        entry_count,
                        inline_value,
                    }
                }
            }
            StaticValue::Bool(v) => FieldValue::Bool(*v),
            StaticValue::Char(v) => FieldValue::Char(*v),
            StaticValue::Float(v) => FieldValue::Float(*v),
            StaticValue::Double(v) => FieldValue::Double(*v),
            StaticValue::Byte(v) => FieldValue::Byte(*v),
            StaticValue::Short(v) => FieldValue::Short(*v),
            StaticValue::Int(v) => FieldValue::Int(*v),
            StaticValue::Long(v) => FieldValue::Long(*v),
        }
    }

    /// Resolves a [`hprof_parser::HprofStringRef`] with caching.
    ///
    /// First call for a given `sref.id` delegates to
    /// `resolve_hprof_string()`; subsequent calls return
    /// the cached `Arc<str>`.
    fn cached_resolve_string(&self, sref: &hprof_parser::HprofStringRef) -> Arc<str> {
        let mut cache = self.string_cache.lock_or_recover();
        if let Some(cached) = cache.get(&sref.id) {
            return Arc::clone(cached);
        }
        let resolved: Arc<str> = self.hfile.resolve_string(sref).into();
        self.memory_counter
            .add(std::mem::size_of::<u64>() + resolved.len());
        cache.insert(sref.id, Arc::clone(&resolved));
        resolved
    }

    pub(super) fn resolve_name(&self, name_string_id: u64) -> String {
        if let Some(name) = self.field_name(name_string_id) {
            return name.to_string();
        }
        self.resolve_hprof_string(name_string_id)
            .unwrap_or_else(|| format!("<unknown:{}>", name_string_id))
    }

    /// Returns cached metadata for a thread, with fallback defaults.
    pub(in crate::engine_impl) fn thread_meta(&self, serial: u32) -> ThreadMetadata {
        self.thread_cache
            .get(&serial)
            .map(|m| ThreadMetadata {
                name: m.name.clone(),
                state: m.state,
            })
            .unwrap_or_else(|| ThreadMetadata {
                name: format!("Thread-{}", serial),
                state: ThreadState::Unknown,
            })
    }

    /// Decodes an object's fields from mmap (no caching).
    ///
    /// This is the full decode + enrichment pass extracted
    /// from the previous `expand_object` body.
    pub(super) fn decode_object_fields(&self, object_id: u64) -> Option<Vec<FieldInfo>> {
        let raw = HprofAccessor::read_instance(self, object_id)?;
        let mut fields = crate::resolvers::decode_fields(&raw, self);
        for field in &mut fields {
            if let crate::engine::FieldValue::ObjectRef {
                id,
                class_name,
                entry_count,
                inline_value,
            } = &mut field.value
            {
                let (resolved_class_name, resolved_entry_count, resolved_inline_value) =
                    self.enrich_object_ref_parts(*id);
                *class_name = resolved_class_name;
                *entry_count = resolved_entry_count;
                *inline_value = resolved_inline_value;
            }
        }
        Some(fields)
    }
}

impl NavigationEngine for Engine {}

use crate::hprof_accessor::HprofAccessor;

impl HprofAccessor for Engine {
    fn class_name(&self, class_object_id: u64) -> Option<&str> {
        self.hfile
            .index
            .class_names_by_id
            .get(&class_object_id)
            .map(|s| s.as_str())
    }

    fn field_name(&self, name_string_id: u64) -> Option<&str> {
        self.hfile
            .index
            .field_names
            .get(&name_string_id)
            .map(|s| s.as_str())
    }

    fn class_dump(&self, class_object_id: u64) -> Option<&hprof_parser::ClassDumpInfo> {
        self.hfile.index.class_dumps.get(&class_object_id)
    }

    fn class_by_serial(&self, class_serial: u32) -> Option<&hprof_parser::ClassDef> {
        self.hfile.index.classes.get(&class_serial)
    }

    fn read_instance(&self, obj_id: u64) -> Option<RawInstance> {
        Self::read_instance(&self.hfile, obj_id)
    }

    fn find_object_array(&self, id: u64) -> Option<(u64, Vec<u64>)> {
        self.hfile.find_object_array(id)
    }

    fn find_object_array_meta(&self, id: u64) -> Option<hprof_parser::ObjectArrayMeta> {
        self.hfile.find_object_array_meta(id)
    }

    fn read_object_array_element(
        &self,
        meta: &hprof_parser::ObjectArrayMeta,
        index: u32,
    ) -> Option<u64> {
        self.hfile.read_object_array_element(meta, index)
    }

    fn find_prim_array(&self, id: u64) -> Option<(u8, Vec<u8>)> {
        self.hfile.find_prim_array(id)
    }

    fn batch_find_instances(&self, ids: &[u64]) -> hprof_parser::BatchResult {
        self.hfile.batch_find_instances(ids)
    }

    fn contains_offset(&self, id: &u64) -> bool {
        self.hfile.index.contains_offset(id)
    }

    fn insert_offset_batch(&self, offsets: &rustc_hash::FxHashMap<u64, u64>) {
        self.hfile.index.insert_offset_batch(offsets)
    }

    fn offset_capacity(&self) -> usize {
        self.hfile.index.offset_capacity()
    }

    fn id_size(&self) -> IdSize {
        self.hfile.id_size()
    }

    fn thread_count(&self) -> usize {
        self.hfile.index.threads.len()
    }

    fn threads_iter(&self) -> Box<dyn Iterator<Item = (&u32, &hprof_parser::HprofThread)> + '_> {
        Box::new(self.hfile.index.threads.iter())
    }

    fn thread_by_serial(&self, serial: u32) -> Option<&hprof_parser::HprofThread> {
        self.hfile.index.threads.get(&serial)
    }

    fn thread_object_id(&self, serial: u32) -> Option<u64> {
        self.hfile.index.thread_object_ids.get(&serial).copied()
    }

    fn stack_trace_frame_ids(&self, trace_serial: u32) -> Option<&[u64]> {
        self.hfile
            .index
            .stack_traces
            .get(&trace_serial)
            .map(|t| t.frame_ids.as_slice())
    }

    fn stack_frame(&self, frame_id: u64) -> Option<&hprof_parser::StackFrame> {
        self.hfile.index.stack_frames.get(&frame_id)
    }

    fn has_java_frame_roots(&self, frame_id: u64) -> bool {
        self.hfile.index.java_frame_roots.contains_key(&frame_id)
    }

    fn java_frame_roots(&self, frame_id: u64) -> Option<&[u64]> {
        self.hfile
            .index
            .java_frame_roots
            .get(&frame_id)
            .map(|v| v.as_slice())
    }

    fn resolve_hprof_string(&self, string_id: u64) -> Option<String> {
        self.hfile
            .index
            .strings
            .get(&string_id)
            .map(|sref| self.cached_resolve_string(sref).to_string())
    }

    fn index_memory_size(&self) -> usize {
        use hprof_api::MemorySize;
        self.hfile.index.memory_size()
    }
}

#[cfg(test)]
impl Engine {
    pub(crate) fn skip_index_count(&self) -> usize {
        self.skip_indexes.len()
    }
}

#[cfg(test)]
mod tests;
