//! Thread resolution: name, state, and cache building.
//!
//! Extracted from `engine_impl/mod.rs` to reduce file
//! size and group thread-related logic together.

use rustc_hash::FxHashMap;

use hprof_api::{MemorySize, ProgressNotifier};
use rayon::prelude::*;

use hprof_parser::HprofFile;

use crate::engine::ThreadState;
use crate::field_utils::{extract_int, extract_obj_ref_id};

use super::Engine;
use super::decode_prim_array_as_string;

/// JVMTI thread state bitmasks.
///
/// See `jdk.internal.misc.VM.toThreadState(int)`.
const JVMTI_THREAD_STATE_RUNNABLE: i32 = 0x0004;
const JVMTI_THREAD_STATE_BLOCKED: i32 = 0x0400;
const JVMTI_THREAD_STATE_WAITING: i32 = 0x0030;

/// Cached metadata for a single thread, resolved once
/// at load time.
pub(super) struct ThreadMetadata {
    pub name: String,
    pub state: ThreadState,
}

impl MemorySize for ThreadMetadata {
    fn memory_size(&self) -> usize {
        std::mem::size_of::<Self>() + self.name.capacity()
    }
}

/// Maps a HotSpot `threadStatus` int to [`ThreadState`].
///
/// Uses the same bitmask logic as `java.lang.Thread.State`
/// via `jdk.internal.misc.VM.toThreadState(int)`:
/// - `0x0004` (bit 2) -> RUNNABLE
/// - `0x0400` (bit 10) -> BLOCKED
/// - `0x0010 | 0x0020` (bits 4-5) -> WAITING
/// - `0x0001` (bit 0) -> NEW
/// - `0x0002` (bit 1) -> TERMINATED
pub(crate) fn thread_state_from_status(status: i32) -> ThreadState {
    if status & JVMTI_THREAD_STATE_RUNNABLE != 0 {
        ThreadState::Runnable
    } else if status & JVMTI_THREAD_STATE_BLOCKED != 0 {
        ThreadState::Blocked
    } else if status & JVMTI_THREAD_STATE_WAITING != 0 {
        ThreadState::Waiting
    } else {
        ThreadState::Unknown
    }
}

impl Engine {
    /// Resolves all thread metadata (name + state) once
    /// at load time.
    ///
    /// Processes threads in chunks with rayon `par_iter`,
    /// reporting incremental progress after each chunk.
    pub(super) fn build_thread_cache(
        hfile: &HprofFile,
        notifier: &mut ProgressNotifier,
    ) -> FxHashMap<u32, ThreadMetadata> {
        let total = hfile.index.threads.len();
        if total == 0 {
            return FxHashMap::default();
        }
        let thread_list: Vec<_> = hfile.index.threads.iter().collect();
        let chunk_size = (total / 10).clamp(1, 50);
        let mut cache = FxHashMap::with_capacity_and_hasher(total, Default::default());
        for chunk in thread_list.chunks(chunk_size) {
            let results: Vec<(u32, ThreadMetadata)> = chunk
                .par_iter()
                .map(|&(&serial, t)| {
                    let heap_result = Self::resolve_thread_from_heap(hfile, t);
                    let (name, state) = match heap_result {
                        Some((n, s)) => (n, s),
                        None => {
                            let name = if t.name_string_id != 0 {
                                hfile
                                    .index
                                    .strings
                                    .get(&t.name_string_id)
                                    .map(|sref| hfile.resolve_string(sref))
                                    .unwrap_or_else(|| format!("Thread-{}", serial))
                            } else {
                                format!("Thread-{}", serial)
                            };
                            (name, ThreadState::Unknown)
                        }
                    };
                    (serial, ThreadMetadata { name, state })
                })
                .collect();
            cache.extend(results);
            notifier.names_resolved(cache.len(), total);
        }
        cache
    }

    /// Resolves thread name and state from the heap
    /// Thread object.
    ///
    /// Returns `None` only if the thread has no heap
    /// object or `find_instance` fails. Name resolution
    /// failure still preserves the state extracted from
    /// `threadStatus`.
    fn resolve_thread_from_heap(
        hfile: &HprofFile,
        t: &hprof_parser::HprofThread,
    ) -> Option<(String, ThreadState)> {
        let &obj_id = hfile.index.thread_object_ids.get(&t.thread_serial)?;
        let raw = Self::read_instance(hfile, obj_id)?;
        let fields = crate::resolver::decode_fields(
            &raw,
            &hfile.index,
            hfile.id_size(),
            hfile.records_bytes(),
        );

        let state = Self::extract_thread_status(hfile, &fields).unwrap_or(ThreadState::Unknown);

        let name = Self::resolve_thread_name_from_fields(hfile, &fields);

        Some((
            name.unwrap_or_else(|| format!("Thread-{}", t.thread_serial)),
            state,
        ))
    }

    /// Extracts `threadStatus` from Thread fields
    /// (JDK <19 direct, JDK 19+ via `holder` ->
    /// `FieldHolder.threadStatus`).
    fn extract_thread_status(
        hfile: &HprofFile,
        fields: &[crate::engine::FieldInfo],
    ) -> Option<ThreadState> {
        if let Some(v) = extract_int(fields, "threadStatus") {
            return Some(thread_state_from_status(v));
        }

        let holder_id = extract_obj_ref_id(fields, "holder").filter(|id| *id != 0)?;
        let holder_raw = Self::read_instance(hfile, holder_id)?;
        let holder_fields = crate::resolver::decode_fields(
            &holder_raw,
            &hfile.index,
            hfile.id_size(),
            hfile.records_bytes(),
        );
        extract_int(&holder_fields, "threadStatus").map(thread_state_from_status)
    }

    /// Extracts the thread name from decoded Thread
    /// instance fields.
    fn resolve_thread_name_from_fields(
        hfile: &HprofFile,
        fields: &[crate::engine::FieldInfo],
    ) -> Option<String> {
        let name_obj_id = extract_obj_ref_id(fields, "name").filter(|id| *id != 0)?;
        let str_raw = Self::read_instance(hfile, name_obj_id)?;
        let str_fields = crate::resolver::decode_fields(
            &str_raw,
            &hfile.index,
            hfile.id_size(),
            hfile.records_bytes(),
        );
        let value_id = extract_obj_ref_id(&str_fields, "value").filter(|id| *id != 0)?;
        let (elem_type, bytes) = Self::read_prim_array(hfile, value_id)?;
        Some(decode_prim_array_as_string(elem_type, &bytes))
    }
}
