//! Abstraction over hprof file data access.
//!
//! Replaces direct `hfile.index.*` field accesses
//! and `Engine::read_instance_public()` static calls
//! with a single trait boundary.

use hprof_parser::{
    BatchResult, ClassDef, ClassDumpInfo, HprofThread, IdSize, ObjectArrayMeta, RawInstance,
    StackFrame,
};
use rustc_hash::FxHashMap;

/// Unified data access for hprof file contents.
///
/// Implemented by both [`Engine`](super::Engine)
/// (with offset cache) and
/// [`HprofFile`](hprof_parser::HprofFile)
/// (direct access). Pagination and resolver modules
/// depend only on this trait.
pub(crate) trait HprofAccessor {
    // --- Class & field metadata ---

    /// Returns the class name for `class_object_id`.
    fn class_name(&self, class_object_id: u64) -> Option<&str>;

    /// Returns the preloaded field name for
    /// `name_string_id`.
    fn field_name(&self, name_string_id: u64) -> Option<&str>;

    /// Returns the class dump info for
    /// `class_object_id`.
    fn class_dump(&self, class_object_id: u64) -> Option<&ClassDumpInfo>;

    /// Returns LOAD_CLASS metadata for a class serial.
    fn class_by_serial(&self, class_serial: u32) -> Option<&ClassDef>;

    // --- Instance / array reads ---

    /// Reads an instance by ID, using offset cache
    /// when available.
    fn read_instance(&self, obj_id: u64) -> Option<RawInstance>;

    /// Finds an object array and returns
    /// `(class_id, element_ids)`.
    fn find_object_array(&self, id: u64) -> Option<(u64, Vec<u64>)>;

    /// Returns metadata for an object array without
    /// reading elements.
    fn find_object_array_meta(&self, id: u64) -> Option<ObjectArrayMeta>;

    /// Reads a single element from an object array
    /// by positional index (O(1)).
    fn read_object_array_element(&self, meta: &ObjectArrayMeta, index: u32) -> Option<u64>;

    /// Finds a primitive array and returns
    /// `(elem_type, bytes)`.
    fn find_prim_array(&self, id: u64) -> Option<(u8, Vec<u8>)>;

    /// Batch-resolves instance offsets for the given
    /// IDs.
    fn batch_find_instances(&self, ids: &[u64]) -> BatchResult;

    // --- Offset cache ---

    /// Returns `true` if the offset cache contains
    /// `id`.
    fn contains_offset(&self, id: &u64) -> bool;

    /// Inserts a batch of object-ID to offset pairs
    /// into the offset cache.
    fn insert_offset_batch(&self, offsets: &FxHashMap<u64, u64>);

    /// Returns the **capacity** (slots) of the instance-offset map.
    ///
    /// Read live by the memory accounting to size the offset cache's footprint
    /// (`fxhashmap_memory_size(capacity)`) without accumulating it into the counter.
    fn offset_capacity(&self) -> usize;

    // --- Format metadata ---

    /// Returns the identifier size (4 or 8 bytes).
    fn id_size(&self) -> IdSize;

    // --- Thread / stack data ---

    /// Returns the number of indexed threads.
    fn thread_count(&self) -> usize;

    /// Returns an iterator over `(serial, thread)`.
    fn threads_iter(&self) -> Box<dyn Iterator<Item = (&u32, &HprofThread)> + '_>;

    /// Returns thread metadata for `serial`.
    fn thread_by_serial(&self, serial: u32) -> Option<&HprofThread>;

    /// Returns the heap object ID for a thread
    /// serial.
    fn thread_object_id(&self, serial: u32) -> Option<u64>;

    /// Returns frame IDs for a stack trace serial.
    fn stack_trace_frame_ids(&self, trace_serial: u32) -> Option<&[u64]>;

    /// Returns the stack frame for `frame_id`.
    fn stack_frame(&self, frame_id: u64) -> Option<&StackFrame>;

    /// Returns `true` if the frame has local
    /// variable roots.
    fn has_java_frame_roots(&self, frame_id: u64) -> bool;

    /// Returns the local variable root object IDs
    /// for `frame_id`.
    fn java_frame_roots(&self, frame_id: u64) -> Option<&[u64]>;

    // --- String resolution ---

    /// Resolves a hprof string ID to its content.
    fn resolve_hprof_string(&self, string_id: u64) -> Option<String>;

    // --- Memory accounting ---

    /// Returns the byte size of the PreciseIndex.
    fn index_memory_size(&self) -> usize;

    // --- Runtime diagnostics ---

    /// Reports that instance decoding stopped at an unrecognized field type,
    /// dropping this field and all following ones (possibly a collection's
    /// `size`). Default is a no-op; the [`Engine`](super::Engine) impl records a
    /// [`RuntimeWarning::LostInstanceFields`](hprof_api::RuntimeWarning). Off-`Engine`
    /// accessors (raw `HprofFile`, background walker, tests) stay silent by
    /// design — the foreground inspection path is where a lost `size` is visible.
    fn report_lost_instance_fields(&self, _class_object_id: u64, _field_type: u8) {}
}

use hprof_parser::HprofFile;

impl HprofAccessor for HprofFile {
    fn class_name(&self, class_object_id: u64) -> Option<&str> {
        self.index.get_class_name(class_object_id)
    }

    fn field_name(&self, name_string_id: u64) -> Option<&str> {
        self.index.get_field_name(name_string_id)
    }

    fn class_dump(&self, class_object_id: u64) -> Option<&ClassDumpInfo> {
        self.index.get_class_dump(class_object_id)
    }

    fn class_by_serial(&self, class_serial: u32) -> Option<&ClassDef> {
        self.index.get_class_def(class_serial)
    }

    fn read_instance(&self, obj_id: u64) -> Option<RawInstance> {
        if let Some(off) = self.index.get_offset(obj_id)
            && let Some(raw) = self.read_instance_at_offset(off)
        {
            return Some(raw);
        }
        if let Some((raw, offset)) = self.find_instance(obj_id) {
            self.index.insert_offset(obj_id, offset);
            return Some(raw);
        }
        None
    }

    fn find_object_array(&self, id: u64) -> Option<(u64, Vec<u64>)> {
        HprofFile::find_object_array(self, id)
    }

    fn find_object_array_meta(&self, id: u64) -> Option<ObjectArrayMeta> {
        HprofFile::find_object_array_meta(self, id)
    }

    fn read_object_array_element(&self, meta: &ObjectArrayMeta, index: u32) -> Option<u64> {
        HprofFile::read_object_array_element(self, meta, index)
    }

    fn find_prim_array(&self, id: u64) -> Option<(u8, Vec<u8>)> {
        HprofFile::find_prim_array(self, id)
    }

    fn batch_find_instances(&self, ids: &[u64]) -> BatchResult {
        HprofFile::batch_find_instances(self, ids)
    }

    fn contains_offset(&self, id: &u64) -> bool {
        self.index.contains_offset(id)
    }

    fn insert_offset_batch(&self, offsets: &FxHashMap<u64, u64>) {
        self.index.insert_offset_batch(offsets)
    }

    fn offset_capacity(&self) -> usize {
        self.index.offset_capacity()
    }

    fn id_size(&self) -> IdSize {
        HprofFile::id_size(self)
    }

    fn thread_count(&self) -> usize {
        self.index.threads_len()
    }

    fn threads_iter(&self) -> Box<dyn Iterator<Item = (&u32, &HprofThread)> + '_> {
        Box::new(self.index.threads_iter())
    }

    fn thread_by_serial(&self, serial: u32) -> Option<&HprofThread> {
        self.index.get_thread(serial)
    }

    fn thread_object_id(&self, serial: u32) -> Option<u64> {
        self.index.get_thread_object_id(serial)
    }

    fn stack_trace_frame_ids(&self, trace_serial: u32) -> Option<&[u64]> {
        self.index.get_stack_trace_frame_ids(trace_serial)
    }

    fn stack_frame(&self, frame_id: u64) -> Option<&StackFrame> {
        self.index.get_stack_frame(frame_id)
    }

    fn has_java_frame_roots(&self, frame_id: u64) -> bool {
        self.index.has_java_frame_root(frame_id)
    }

    fn java_frame_roots(&self, frame_id: u64) -> Option<&[u64]> {
        self.index.get_java_frame_roots(frame_id)
    }

    fn resolve_hprof_string(&self, string_id: u64) -> Option<String> {
        self.index
            .get_string(string_id)
            .map(|sref| self.resolve_string(sref))
    }

    fn index_memory_size(&self) -> usize {
        use hprof_api::MemorySize;
        self.index.memory_size()
    }
}
