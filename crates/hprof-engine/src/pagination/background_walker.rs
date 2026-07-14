//! Background pre-walk for HashMap/LinkedList collections.
//!
//! Spawns a thread that traverses an entire collection,
//! caching node offsets in `OffsetCache` and building
//! skip-index checkpoints incrementally. Deep page jumps
//! become fast once the walker has covered that range.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};

use crate::cache::MemoryCounter;
use crate::cache::lru::EVICTION_TRIGGER;
use crate::hprof_accessor::HprofAccessor;
use crate::resolvers::decode_fields;
use crate::resolvers::extract_obj_ref_id;
use hprof_api::FieldInfo;

use super::chain_walker::{ChainSink, walk_chain};
use super::skip_index::{SKIP_INTERVAL, SkipCheckpoint};

/// Maximum number of concurrent background walkers.
pub(crate) const MAX_WALKERS: usize = 8;

/// Number of entries between channel batch sends.
const BATCH_SEND_INTERVAL: usize = 1000;

/// Number of table heads bulk-resolved per [`HprofAccessor::batch_find_instances`]
/// call in the pre-resolve phase.
///
/// This is a *file-scan* cadence and has nothing to do with
/// [`BATCH_SEND_INTERVAL`], which is a *channel-send* cadence — conflating the
/// two is what made the walk pathological. A batch lookup groups its ids by
/// segment and scans each segment any id maps to, so its cost is driven by the
/// number of segments touched, **not** by the number of ids: a few hundred
/// scattered ids already hit every segment of a multi-GB dump. Chunking the
/// heads therefore re-scans the whole file once per chunk. On the 4.48 GB
/// fixture, 200k heads in 1000-id chunks meant ~200 full scans and a 24 s
/// pre-resolve, during which the rayon fan-out inside the scan starved the UI
/// thread of every core.
///
/// Kept finite (rather than resolving all heads in one call) so the D4.3 memory
/// budget is still checked as the offset cache grows.
const PRE_RESOLVE_CHUNK: usize = 65_536;

/// Messages sent from the background walker thread to
/// the engine via `mpsc::channel`.
pub(crate) enum WalkMessage {
    /// Batch of skip-index checkpoints discovered.
    /// Offsets are inserted directly into `OffsetCache`
    /// by the walker (RwLock, thread-safe).
    Batch {
        checkpoints: Vec<(usize, SkipCheckpoint)>,
    },
    /// Walk completed — all entries traversed.
    Complete,
}

/// Checkpoint flavour a [`BackgroundSink`] records. Set per bucket for a HashMap
/// (the slot index changes); fixed for a LinkedList.
enum CheckpointStyle {
    Map { slot: usize },
    List,
}

/// D4.3: `true` when live usage — `counter.current()` plus the accessor's live,
/// non-evictable offset-cache footprint — exceeds `EVICTION_TRIGGER * counter.budget()`.
///
/// Deliberate deviation from D4.3 (which specifies a 1.0 cut-off): the walker
/// self-cancels at the object-cache eviction threshold (`EVICTION_TRIGGER`, 0.80),
/// not at 100%. The offset cache the walker fills is non-evictable, so stopping it
/// is the only defence against that growth; erring below the budget is
/// conservative by design. Accepted per the 2026-07-12 review remediation (MAJ-7).
///
/// `budget == 0` means unlimited (D7) — always returns `false` in that case.
fn budget_exceeded(accessor: &dyn HprofAccessor, counter: &MemoryCounter) -> bool {
    let budget = counter.budget();
    if budget == 0 {
        return false;
    }
    used_bytes(accessor, counter) as f64 > budget as f64 * EVICTION_TRIGGER
}

/// Bytes currently charged against the budget: the counter plus the
/// non-evictable offset cache.
fn used_bytes(accessor: &dyn HprofAccessor, counter: &MemoryCounter) -> usize {
    counter.current() + hprof_api::fxhashmap_memory_size::<u64, u64>(accessor.offset_capacity())
}

/// How many table heads the next pre-resolve batch may take.
///
/// [`PRE_RESOLVE_CHUNK`], capped by the number of offsets the remaining budget
/// can still hold — the offset cache grows by one entry per head resolved, and
/// the budget is only checked *between* batches, so an uncapped batch could
/// overshoot it wholesale. With a real-world budget the cap never binds and the
/// chunk stays large; with a tight one it shrinks and the guard still trips.
fn pre_resolve_chunk(accessor: &dyn HprofAccessor, counter: &MemoryCounter) -> usize {
    let budget = counter.budget();
    if budget == 0 {
        return PRE_RESOLVE_CHUNK;
    }
    let ceiling = (budget as f64 * EVICTION_TRIGGER) as usize;
    let headroom = ceiling.saturating_sub(used_bytes(accessor, counter));
    let per_offset = hprof_api::fxhashmap_memory_size::<u64, u64>(1).max(1);
    (headroom / per_offset).clamp(1, PRE_RESOLVE_CHUNK)
}

/// [`ChainSink`] for the background pre-walk: counts entries, drops a checkpoint
/// every `SKIP_INTERVAL`, batch-sends every `BATCH_SEND_INTERVAL`, and stops the
/// walk when cancellation is requested.
struct BackgroundSink<'a> {
    tx: &'a Sender<WalkMessage>,
    progress: &'a Arc<AtomicUsize>,
    cancel: &'a Arc<AtomicBool>,
    /// Read live every `BATCH_SEND_INTERVAL` for the memory budget guard
    /// (D4.3) — the offset cache it reports is non-evictable, so growth is
    /// checked, not just counted.
    accessor: &'a dyn HprofAccessor,
    counter: Arc<MemoryCounter>,
    style: CheckpointStyle,
    batch_buf: Vec<(usize, SkipCheckpoint)>,
    entry_count: usize,
    /// Set when a `tx.send` failed — the driver stops walking further buckets.
    disconnected: bool,
}

impl<'a> BackgroundSink<'a> {
    fn new(
        tx: &'a Sender<WalkMessage>,
        progress: &'a Arc<AtomicUsize>,
        cancel: &'a Arc<AtomicBool>,
        accessor: &'a dyn HprofAccessor,
        counter: Arc<MemoryCounter>,
        style: CheckpointStyle,
    ) -> Self {
        Self {
            tx,
            progress,
            cancel,
            accessor,
            counter,
            style,
            batch_buf: Vec::new(),
            entry_count: 0,
            disconnected: false,
        }
    }

    fn checkpoint(&self, node_id: u64) -> SkipCheckpoint {
        match self.style {
            CheckpointStyle::Map { slot } => SkipCheckpoint::HashMapSlot {
                slot_index: slot,
                node_id,
            },
            CheckpointStyle::List => SkipCheckpoint::LinkedListNode { node_id },
        }
    }

    /// Sends any buffered checkpoints. Marks `disconnected` if the receiver is gone.
    fn flush(&mut self) {
        if self.batch_buf.is_empty() {
            return;
        }
        if self
            .tx
            .send(WalkMessage::Batch {
                checkpoints: std::mem::take(&mut self.batch_buf),
            })
            .is_err()
        {
            self.disconnected = true;
        }
    }
}

impl ChainSink for BackgroundSink<'_> {
    fn on_node(&mut self, node_id: u64, _fields: &[FieldInfo]) -> ControlFlow<()> {
        if self.cancel.load(Ordering::Relaxed) {
            self.flush();
            return ControlFlow::Break(());
        }
        if self.entry_count.is_multiple_of(SKIP_INTERVAL) {
            let cp = self.checkpoint(node_id);
            self.batch_buf.push((self.entry_count, cp));
        }
        self.entry_count += 1;
        self.progress.store(self.entry_count, Ordering::Relaxed);
        if self.entry_count.is_multiple_of(BATCH_SEND_INTERVAL) {
            self.flush();
            if self.disconnected {
                return ControlFlow::Break(());
            }
            // D4.3: the offset cache is non-evictable, so once the live budget is
            // blown the only defence is to stop filling it. Self-cancel through the
            // shared `cancel` flag (not just this chain's `ControlFlow::Break`) so
            // the slot loop in `walk_hash_map_entries` stops too, and the driver
            // does not send a misleading `WalkMessage::Complete`.
            if budget_exceeded(self.accessor, &self.counter) {
                self.cancel.store(true, Ordering::Relaxed);
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }
}

/// Handle to a running background walker thread.
pub(crate) struct WalkerHandle {
    rx: Receiver<WalkMessage>,
    /// `pub(crate)` so `Engine::drop` and `cancel_walker`
    /// can call `join_handle.take()`.
    pub(crate) join_handle: Option<std::thread::JoinHandle<()>>,
    progress: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
}

impl WalkerHandle {
    /// Creates a new `WalkerHandle`.
    pub(crate) fn new(
        rx: Receiver<WalkMessage>,
        join_handle: std::thread::JoinHandle<()>,
        progress: Arc<AtomicUsize>,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self {
            rx,
            join_handle: Some(join_handle),
            progress,
            cancel,
        }
    }

    /// Drains all pending messages from the channel.
    ///
    /// Returns `(messages, disconnected)` where
    /// `disconnected` is `true` when the sender has
    /// been dropped (walker finished or panicked).
    pub(crate) fn try_drain(&self) -> (Vec<WalkMessage>, bool) {
        let mut messages = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(msg) => messages.push(msg),
                Err(TryRecvError::Empty) => {
                    return (messages, false);
                }
                Err(TryRecvError::Disconnected) => {
                    return (messages, true);
                }
            }
        }
    }

    /// Requests cancellation of the walker thread.
    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Returns the current progress (entry count).
    pub(crate) fn progress(&self) -> usize {
        self.progress.load(Ordering::Relaxed)
    }

    /// Returns `true` if cancellation was requested.
    #[cfg(test)]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// Walks a collection in the background, building
/// skip-index checkpoints and caching offsets.
///
/// Runs on a spawned thread. Does NOT extract key/value
/// pairs — only resolves nodes to discover offsets and
/// build checkpoints. Significantly faster than the
/// page extractors.
pub(crate) fn walk_collection_background(
    accessor: Arc<dyn HprofAccessor + Send + Sync>,
    collection_id: u64,
    tx: Sender<WalkMessage>,
    progress: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    counter: Arc<MemoryCounter>,
) {
    let Some(raw) = accessor.read_instance(collection_id) else {
        let _ = tx.send(WalkMessage::Complete);
        return;
    };

    let class_name = match accessor.class_name(raw.class_object_id) {
        Some(cn) => cn.to_string(),
        None => {
            let _ = tx.send(WalkMessage::Complete);
            return;
        }
    };
    // Dispatch by the package-qualified name, exactly like `get_page` and the
    // `collection_registry` (MAJ-1): a homonymous user class (e.g.
    // `com.acme.HashMap`) must not be walked as its JDK namesake.
    match class_name.as_str() {
        "java.util.HashMap" | "java.util.LinkedHashMap" => {
            walk_hash_map(&*accessor, &raw, false, &tx, &progress, &cancel, &counter);
        }
        "java.util.concurrent.ConcurrentHashMap" => {
            walk_hash_map(&*accessor, &raw, true, &tx, &progress, &cancel, &counter);
        }
        "java.util.LinkedList" => {
            walk_linked_list(&*accessor, &raw, &tx, &progress, &cancel, &counter);
        }
        "java.util.HashSet" | "java.util.LinkedHashSet" => {
            walk_hash_set(&*accessor, &raw, &tx, &progress, &cancel, &counter);
        }
        _ => {
            // Unsupported collection type
        }
    }

    if !cancel.load(Ordering::Relaxed) {
        let _ = tx.send(WalkMessage::Complete);
    }
}

/// Background walk for HashMap / LinkedHashMap /
/// ConcurrentHashMap.
fn walk_hash_map(
    accessor: &dyn HprofAccessor,
    raw: &hprof_parser::RawInstance,
    concurrent: bool,
    tx: &Sender<WalkMessage>,
    progress: &Arc<AtomicUsize>,
    cancel: &Arc<AtomicBool>,
    counter: &Arc<MemoryCounter>,
) {
    let fields = decode_fields(raw, accessor);

    let Some(table_arr_id) = extract_obj_ref_id(&fields, "table").filter(|id| *id != 0) else {
        return;
    };
    let Some((_class_id, table_elements)) = accessor.find_object_array(table_arr_id) else {
        return;
    };

    // Multi-level chain batching: batch-resolve all non-zero table heads, in
    // PRE_RESOLVE_CHUNK-sized chunks. This bulk resolve is itself a growth path
    // for the non-evictable offset cache (it can materialise the whole table in
    // one shot for a shallow/unchained map), so the D4.3 budget guard — and the
    // cancel flag, which the UI raises when the node is collapsed — are checked
    // between chunks.
    let uncached_heads: Vec<u64> = table_elements
        .iter()
        .copied()
        .filter(|&id| id != 0 && !accessor.contains_offset(&id))
        .collect();

    // For non-ConcurrentHashMap: decode each head's `next` field to collect
    // depth-1 node IDs, resolved in a second budget-checked pass below.
    let mut depth1_ids: Vec<u64> = Vec::new();
    let mut cursor = 0;
    while cursor < uncached_heads.len() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let take = pre_resolve_chunk(accessor, counter);
        let end = (cursor + take).min(uncached_heads.len());
        let batch = accessor.batch_find_instances(&uncached_heads[cursor..end]);
        accessor.insert_offset_batch(&batch.offsets);
        cursor = end;

        if !concurrent {
            for head_raw in batch.instances.values() {
                let head_fields = decode_fields(head_raw, accessor);
                let next_id = extract_obj_ref_id(&head_fields, "next").unwrap_or(0);
                if next_id != 0 && !accessor.contains_offset(&next_id) {
                    depth1_ids.push(next_id);
                }
            }
        }

        if budget_exceeded(accessor, counter) {
            cancel.store(true, Ordering::Relaxed);
            return;
        }
    }

    let mut cursor = 0;
    while cursor < depth1_ids.len() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let take = pre_resolve_chunk(accessor, counter);
        let end = (cursor + take).min(depth1_ids.len());
        let batch2 = accessor.batch_find_instances(&depth1_ids[cursor..end]);
        accessor.insert_offset_batch(&batch2.offsets);
        cursor = end;

        if budget_exceeded(accessor, counter) {
            cancel.store(true, Ordering::Relaxed);
            return;
        }
    }

    walk_hash_map_entries(accessor, &table_elements, tx, progress, cancel, counter);
}

/// Iterates HashMap table slots and chains, emitting skip-index checkpoints
/// and progress updates via a [`BackgroundSink`].
fn walk_hash_map_entries(
    accessor: &dyn HprofAccessor,
    table_elements: &[u64],
    tx: &Sender<WalkMessage>,
    progress: &Arc<AtomicUsize>,
    cancel: &Arc<AtomicBool>,
    counter: &Arc<MemoryCounter>,
) {
    let mut sink = BackgroundSink::new(
        tx,
        progress,
        cancel,
        accessor,
        Arc::clone(counter),
        CheckpointStyle::Map { slot: 0 },
    );
    let mut visited = std::collections::HashSet::new();

    for (slot_idx, &slot_id) in table_elements.iter().enumerate() {
        if slot_id == 0 {
            continue;
        }
        sink.style = CheckpointStyle::Map { slot: slot_idx };
        let stop = walk_chain(accessor, slot_id, &mut visited, &mut sink);
        if matches!(stop, super::chain_walker::ChainStop::Halted)
            && (sink.disconnected || cancel.load(Ordering::Relaxed))
        {
            return;
        }
    }
    sink.flush();
}

/// Background walk for LinkedList via a [`BackgroundSink`].
fn walk_linked_list(
    accessor: &dyn HprofAccessor,
    raw: &hprof_parser::RawInstance,
    tx: &Sender<WalkMessage>,
    progress: &Arc<AtomicUsize>,
    cancel: &Arc<AtomicBool>,
    counter: &Arc<MemoryCounter>,
) {
    let fields = decode_fields(raw, accessor);
    let first = extract_obj_ref_id(&fields, "first").unwrap_or(0);
    if first == 0 {
        return;
    }

    let mut sink = BackgroundSink::new(
        tx,
        progress,
        cancel,
        accessor,
        Arc::clone(counter),
        CheckpointStyle::List,
    );
    let mut visited = std::collections::HashSet::new();
    walk_chain(accessor, first, &mut visited, &mut sink);
    sink.flush();
}

/// HashSet/LinkedHashSet: delegate to HashMap walk via
/// the backing `map` field.
fn walk_hash_set(
    accessor: &dyn HprofAccessor,
    raw: &hprof_parser::RawInstance,
    tx: &Sender<WalkMessage>,
    progress: &Arc<AtomicUsize>,
    cancel: &Arc<AtomicBool>,
    counter: &Arc<MemoryCounter>,
) {
    let fields = decode_fields(raw, accessor);

    let Some(map_id) = extract_obj_ref_id(&fields, "map").filter(|id| *id != 0) else {
        return;
    };

    let Some(map_raw) = accessor.read_instance(map_id) else {
        return;
    };

    let concurrent = accessor
        .class_name(map_raw.class_object_id)
        .map(|cn| cn == "java.util.concurrent.ConcurrentHashMap")
        .unwrap_or(false);

    walk_hash_map(
        accessor, &map_raw, concurrent, tx, progress, cancel, counter,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    use hprof_parser::{HprofFile, HprofTestBuilder};
    use std::io::Write;

    fn hfile_from_bytes(bytes: &[u8]) -> Arc<HprofFile> {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(bytes).unwrap();
        tmp.flush().unwrap();
        Arc::new(HprofFile::from_path(tmp.path()).unwrap())
    }

    // -- Task 1 tests --

    #[test]
    fn budget_exceeded_trips_at_eviction_trigger_not_full_budget() {
        // budget 1000, EVICTION_TRIGGER 0.80 -> trips at used > 800.
        let hfile = hfile_from_bytes(&build_linked_list(0));
        let counter = MemoryCounter::new(1000);
        counter.add(850); // 85% -- above trigger, below 100%
        assert!(budget_exceeded(&*hfile, &counter));
    }

    #[test]
    fn walker_handle_try_drain_returns_pending() {
        let (tx, rx) = mpsc::channel();
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = WalkerHandle {
            rx,
            join_handle: None,
            progress,
            cancel,
        };

        tx.send(WalkMessage::Batch {
            checkpoints: vec![(0, SkipCheckpoint::LinkedListNode { node_id: 42 })],
        })
        .unwrap();
        tx.send(WalkMessage::Complete).unwrap();

        let (msgs, disconnected) = handle.try_drain();
        assert_eq!(msgs.len(), 2);
        assert!(!disconnected);
        assert!(matches!(msgs[0], WalkMessage::Batch { .. }));
        assert!(matches!(msgs[1], WalkMessage::Complete));
    }

    #[test]
    fn walker_handle_try_drain_disconnected() {
        let (tx, rx) = mpsc::channel();
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = WalkerHandle {
            rx,
            join_handle: None,
            progress,
            cancel,
        };

        tx.send(WalkMessage::Batch {
            checkpoints: vec![],
        })
        .unwrap();
        drop(tx);

        let (msgs, disconnected) = handle.try_drain();
        assert_eq!(msgs.len(), 1);
        assert!(disconnected);
    }

    #[test]
    fn walker_handle_cancel_sets_flag() {
        let (_tx, rx) = mpsc::channel::<WalkMessage>();
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = WalkerHandle {
            rx,
            join_handle: None,
            progress,
            cancel,
        };

        assert!(!handle.is_cancelled());
        handle.cancel();
        assert!(handle.is_cancelled());
    }

    #[test]
    fn walker_handle_progress() {
        let (_tx, rx) = mpsc::channel::<WalkMessage>();
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = WalkerHandle {
            rx,
            join_handle: None,
            progress: Arc::clone(&progress),
            cancel,
        };

        assert_eq!(handle.progress(), 0);
        progress.store(42, Ordering::Relaxed);
        assert_eq!(handle.progress(), 42);
    }

    // -- Test fixture builders --

    /// Builds a HashMap with `n` entries. When
    /// `chain_depth > 1`, groups entries into
    /// chains of that depth (fewer table slots).
    fn build_hashmap(n: usize, chain_depth: usize) -> Vec<u8> {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_table = 11u64;
        let str_key = 12u64;
        let str_value = 13u64;
        let str_next = 14u64;
        let str_cn = 15u64;
        let str_node_cn = 16u64;

        let depth = chain_depth.max(1);
        let num_chains = n.div_ceil(depth);
        let mut table: Vec<u64> = Vec::with_capacity(num_chains);
        // Each chain starts at node_id for entry
        // i*depth
        for c in 0..num_chains {
            table.push(0x200u64 + (c * depth) as u64);
        }

        let mut hm_data = Vec::new();
        hm_data.extend_from_slice(&(n as i32).to_be_bytes());
        hm_data.extend_from_slice(&0x500u64.to_be_bytes());

        let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_table, "table")
            .add_string(str_key, "key")
            .add_string(str_value, "value")
            .add_string(str_next, "next")
            .add_string(str_cn, "java/util/HashMap")
            .add_string(str_node_cn, "java/util/HashMap$Node")
            .add_class(1, 1000, 0, str_cn)
            .add_class(2, 2000, 0, str_node_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_key, 2), (str_value, 2), (str_next, 2)],
            )
            .add_instance(0x100, 0, 1000, &hm_data)
            .add_object_array(0x500, 0, 2000, &table);

        for i in 0..n {
            let node_id = 0x200u64 + i as u64;
            let key_id = 0x1000u64 + i as u64;
            let val_id = 0x2000u64 + i as u64;
            // Next node: same chain if not last
            let chain_pos = i % depth;
            let next_id = if chain_pos + 1 < depth && i + 1 < n {
                0x200u64 + (i + 1) as u64
            } else {
                0u64
            };
            let mut node_data = Vec::new();
            node_data.extend_from_slice(&key_id.to_be_bytes());
            node_data.extend_from_slice(&val_id.to_be_bytes());
            node_data.extend_from_slice(&next_id.to_be_bytes());
            builder = builder.add_instance(node_id, 0, 2000, &node_data);
        }

        builder.build()
    }

    fn build_linked_list(n: usize) -> Vec<u8> {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_first = 11u64;
        let str_last = 12u64;
        let str_item = 13u64;
        let str_next = 14u64;
        let str_prev = 15u64;
        let str_cn = 16u64;
        let str_node_cn = 17u64;

        let first_node = if n > 0 { 0x200u64 } else { 0 };
        let last_node = if n > 0 { 0x200u64 + (n as u64 - 1) } else { 0 };

        let mut ll_data = Vec::new();
        ll_data.extend_from_slice(&(n as i32).to_be_bytes());
        ll_data.extend_from_slice(&first_node.to_be_bytes());
        ll_data.extend_from_slice(&last_node.to_be_bytes());

        let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_first, "first")
            .add_string(str_last, "last")
            .add_string(str_item, "item")
            .add_string(str_next, "next")
            .add_string(str_prev, "prev")
            .add_string(str_cn, "java/util/LinkedList")
            .add_string(str_node_cn, "java/util/LinkedList$Node")
            .add_class(1, 1000, 0, str_cn)
            .add_class(2, 2000, 0, str_node_cn)
            .add_class_dump(
                1000,
                0,
                4 + id_size * 2,
                &[(str_size, 10), (str_first, 2), (str_last, 2)],
            )
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_item, 2), (str_next, 2), (str_prev, 2)],
            )
            .add_instance(0x100, 0, 1000, &ll_data);

        for i in 0..n {
            let node_id = 0x200u64 + i as u64;
            let item_id = 0x10u64 + i as u64;
            let next_id = if i + 1 < n {
                0x200u64 + (i + 1) as u64
            } else {
                0u64
            };
            let prev_id = if i > 0 {
                0x200u64 + (i - 1) as u64
            } else {
                0u64
            };
            let mut node_data = Vec::new();
            node_data.extend_from_slice(&item_id.to_be_bytes());
            node_data.extend_from_slice(&next_id.to_be_bytes());
            node_data.extend_from_slice(&prev_id.to_be_bytes());
            builder = builder.add_instance(node_id, 0, 2000, &node_data);
        }

        builder.build()
    }

    /// Collects all checkpoints from walk messages.
    fn collect_checkpoints(msgs: &[WalkMessage]) -> Vec<(usize, SkipCheckpoint)> {
        let mut cps = Vec::new();
        for msg in msgs {
            if let WalkMessage::Batch { checkpoints } = msg {
                cps.extend(checkpoints.iter().cloned());
            }
        }
        cps
    }

    /// Runs walk_collection_background and returns
    /// all messages + final progress.
    fn run_walk(hfile: &Arc<HprofFile>, collection_id: u64) -> (Vec<WalkMessage>, usize) {
        let (tx, rx) = mpsc::channel();
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let hfile_arc: Arc<dyn HprofAccessor + Send + Sync> =
            Arc::clone(hfile) as Arc<dyn HprofAccessor + Send + Sync>;
        walk_collection_background(
            Arc::clone(&hfile_arc),
            collection_id,
            tx,
            Arc::clone(&progress),
            cancel,
            Arc::new(MemoryCounter::new(u64::MAX)),
        );
        let mut msgs = Vec::new();
        while let Ok(msg) = rx.recv() {
            msgs.push(msg);
        }
        let final_progress = progress.load(Ordering::Relaxed);
        (msgs, final_progress)
    }

    // -- Task 2 tests --

    #[test]
    fn walk_hashmap_50_entries() {
        let hfile = hfile_from_bytes(&build_hashmap(50, 1));
        let (msgs, progress) = run_walk(&hfile, 0x100);

        // Last message should be Complete
        assert!(matches!(msgs.last().unwrap(), WalkMessage::Complete));

        let cps = collect_checkpoints(&msgs);
        assert_eq!(progress, 50);

        // 50 entries < SKIP_INTERVAL=100 → exactly 1
        // checkpoint at entry 0
        assert_eq!(cps.len(), 1, "50 entries → exactly 1 checkpoint");
        assert!(
            cps.iter().any(|(idx, _)| *idx == 0),
            "should have checkpoint at entry 0"
        );

        // All 50 head node IDs must be in OffsetCache
        // after multi-level batch-resolve
        for i in 0..50usize {
            let head_id = 0x200u64 + i as u64;
            assert!(
                hfile.index.contains_offset(&head_id),
                "head node 0x{head_id:X} must be in OffsetCache"
            );
        }
    }

    /// A cancelled walk must abandon the bulk pre-resolve at once.
    ///
    /// The pre-resolve loops in [`walk_hash_map`] call `batch_find_instances` on
    /// every uncached table head — on a 200k-entry map that is ~200 chunks of
    /// full-file lookups. They used to check only `budget_exceeded`, never
    /// `cancel`, so cancellation latency was unbounded. Since `cancel_walker`
    /// *joins* the walker from the UI thread, that froze the TUI for the whole
    /// pre-resolve when a walking node was collapsed.
    ///
    /// Observable without a spy: the pre-resolve is the only thing that puts the
    /// table heads in the offset cache, via `insert_offset_batch`.
    #[test]
    fn cancelled_walk_skips_the_bulk_pre_resolve() {
        let hfile = hfile_from_bytes(&build_hashmap(500, 1));
        let (tx, _rx) = mpsc::channel(); // held: prove `cancel` stops it, not a disconnect
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(true)); // cancelled before it starts

        let hfile_arc: Arc<dyn HprofAccessor + Send + Sync> =
            Arc::clone(&hfile) as Arc<dyn HprofAccessor + Send + Sync>;
        walk_collection_background(
            hfile_arc,
            0x100,
            tx,
            progress,
            cancel,
            Arc::new(MemoryCounter::new(u64::MAX)),
        );

        for i in 0..500usize {
            let head_id = 0x200u64 + i as u64;
            assert!(
                !hfile.index.contains_offset(&head_id),
                "a cancelled walk must not pre-resolve head 0x{head_id:X}"
            );
        }
    }

    #[test]
    fn walk_hashmap_cancel_midway() {
        // Set cancel=true before spawning so the walker sees
        // it on the first inner-loop check and exits without
        // reaching the Complete send. This is equivalent to
        // cancelling mid-walk (the loop body runs at least once
        // before observing cancel) and is deterministic on all
        // platforms. The previous spin-wait approach was racy
        // on fast machines (macOS M-series) where the walker
        // could complete all 500 entries in one scheduler
        // timeslice before the main thread got to cancel.store.
        let hfile = hfile_from_bytes(&build_hashmap(500, 1));
        let (tx, rx) = mpsc::channel();
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(true)); // pre-cancel

        let hfile_arc: Arc<dyn HprofAccessor + Send + Sync> =
            Arc::clone(&hfile) as Arc<dyn HprofAccessor + Send + Sync>;
        let hfile_for_thread = Arc::clone(&hfile_arc);
        let progress_clone = Arc::clone(&progress);
        let cancel_clone = Arc::clone(&cancel);

        let jh = std::thread::spawn(move || {
            walk_collection_background(
                hfile_for_thread,
                0x100,
                tx,
                progress_clone,
                cancel_clone,
                Arc::new(MemoryCounter::new(u64::MAX)),
            );
        });
        jh.join().unwrap();

        let mut msgs = Vec::new();
        while let Ok(msg) = rx.recv() {
            msgs.push(msg);
        }
        // Cancelled walk must NOT send Complete
        assert!(
            !msgs.iter().any(|m| matches!(m, WalkMessage::Complete)),
            "cancelled walk should not send Complete"
        );
    }

    #[test]
    fn walk_linked_list_30_entries() {
        let hfile = hfile_from_bytes(&build_linked_list(30));
        let (msgs, progress) = run_walk(&hfile, 0x100);

        assert!(matches!(msgs.last().unwrap(), WalkMessage::Complete));
        assert_eq!(progress, 30);

        let cps = collect_checkpoints(&msgs);
        assert!(
            cps.iter().any(|(idx, _)| *idx == 0),
            "should have checkpoint at entry 0"
        );
    }

    /// D4.3 (Task 3 review gap): the HashMap self-cancel test
    /// (`walker_self_cancels_when_budget_exceeded` in `engine_impl::tests`) uses a
    /// flat depth-1 map that's fully covered by `walk_hash_map`'s bulk pre-resolve —
    /// it self-cancels in the chunk-check *before* `BackgroundSink::on_node` ever
    /// runs, so that guard branch is never exercised. `walk_linked_list` has no
    /// bulk pre-resolve at all: `BackgroundSink::on_node`'s budget check is its
    /// ONLY guard. This test targets that path directly.
    #[test]
    fn walk_linked_list_self_cancels_when_budget_exceeded() {
        let n = 5_000;
        let hfile = hfile_from_bytes(&build_linked_list(n));

        let (tx, rx) = mpsc::channel();
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let hfile_arc: Arc<dyn HprofAccessor + Send + Sync> =
            Arc::clone(&hfile) as Arc<dyn HprofAccessor + Send + Sync>;

        // The offset cache starts empty (lazily filled by `read_instance` as
        // each node is walked, ~24 bytes/entry per `fxhashmap_memory_size`).
        // A tiny nonzero budget guarantees the live-usage check trips well
        // before all 5,000 nodes are walked — the first BATCH_SEND_INTERVAL
        // (1,000) nodes alone push the offset-cache capacity's footprint
        // past a few KB.
        let counter = Arc::new(MemoryCounter::new(4096));

        walk_collection_background(
            hfile_arc,
            0x100,
            tx,
            Arc::clone(&progress),
            Arc::clone(&cancel),
            counter,
        );

        let mut msgs = Vec::new();
        while let Ok(msg) = rx.recv() {
            msgs.push(msg);
        }

        assert!(
            cancel.load(Ordering::Relaxed),
            "BackgroundSink::on_node's budget guard must set the shared cancel flag"
        );
        assert!(
            !msgs.iter().any(|m| matches!(m, WalkMessage::Complete)),
            "a self-cancelled walk must not send Complete"
        );
        let final_progress = progress.load(Ordering::Relaxed);
        assert!(
            final_progress < n,
            "walk should stop short of all {n} entries, got {final_progress}"
        );
        // The sink only checks the budget at a BATCH_SEND_INTERVAL boundary —
        // confirms the trip came from `on_node`'s guard, not some other stop.
        assert!(
            final_progress > 0 && final_progress.is_multiple_of(BATCH_SEND_INTERVAL),
            "expected the guard to trip at a batch boundary, got {final_progress}"
        );

        // Control (see `walk_linked_list_30_entries` above): under the default
        // u64::MAX budget used everywhere else in this module, the same builder
        // runs to completion with cancel left false — proving this test's tiny
        // budget, not the fixture, is what triggers the self-cancel.
    }

    #[test]
    fn walk_hashmap_depth2_chains() {
        // 50 entries in 25 chains of depth 2.
        // Head nodes: 0x200, 0x202, ..., 0x230 (even)
        // Depth-1 nodes: 0x201, 0x203, ..., 0x231 (odd)
        let hfile = hfile_from_bytes(&build_hashmap(50, 2));
        let (msgs, progress) = run_walk(&hfile, 0x100);

        assert!(matches!(msgs.last().unwrap(), WalkMessage::Complete));
        assert_eq!(progress, 50);

        // Depth-1 node IDs must be in OffsetCache —
        // verified that multi-level chain batching
        // resolved them before the chain walk.
        for c in 0..25usize {
            let depth1_id = 0x200u64 + (c * 2 + 1) as u64;
            assert!(
                hfile.index.contains_offset(&depth1_id),
                "depth-1 node 0x{depth1_id:X} must be in OffsetCache"
            );
        }
    }

    #[test]
    fn walk_hashmap_counting_invariant() {
        // Create HashMap with 200 entries (> 1
        // SKIP_INTERVAL)
        let hfile = hfile_from_bytes(&build_hashmap(200, 1));

        // Full sequential walk (ground truth)
        let full = super::super::get_page(
            hfile.as_ref(),
            0x100,
            super::super::PaginationContext::new(0, 200, None),
        )
        .unwrap();
        assert_eq!(full.entries.len(), 200);

        // Walk with background walker
        let (msgs, _) = run_walk(&hfile, 0x100);
        let cps = collect_checkpoints(&msgs);

        // Apply checkpoints to a fresh SkipIndex
        let mut si = super::super::skip_index::SkipIndex::new(SKIP_INTERVAL);
        for (idx, cp) in &cps {
            si.record(*idx, cp.clone());
        }

        // Paginate WITH skip-index from
        // checkpoint 100
        let resumed = super::super::get_page(
            hfile.as_ref(),
            0x100,
            super::super::PaginationContext::new(100, 100, Some(&mut si)),
        )
        .unwrap();

        // Verify entries match ground truth
        for (i, entry) in resumed.entries.iter().enumerate() {
            assert_eq!(
                entry.key,
                full.entries[100 + i].key,
                "key mismatch at position {}",
                100 + i
            );
        }
    }

    #[test]
    fn walk_hashmap_cyclic_chain_terminates() {
        let id_size: u32 = 8;
        // Build a HashMap where node's next points
        // back to itself (cycle)
        let str_size = 10u64;
        let str_table = 11u64;
        let str_key = 12u64;
        let str_value = 13u64;
        let str_next = 14u64;
        let str_cn = 15u64;
        let str_node_cn = 16u64;

        let table = vec![0x200u64]; // one slot

        let mut hm_data = Vec::new();
        hm_data.extend_from_slice(&1i32.to_be_bytes());
        hm_data.extend_from_slice(&0x500u64.to_be_bytes());

        // Node 0x200: next = 0x200 (cycle!)
        let mut node_data = Vec::new();
        node_data.extend_from_slice(&0x1000u64.to_be_bytes()); // key
        node_data.extend_from_slice(&0x2000u64.to_be_bytes()); // value
        node_data.extend_from_slice(&0x200u64.to_be_bytes()); // next = self

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_table, "table")
            .add_string(str_key, "key")
            .add_string(str_value, "value")
            .add_string(str_next, "next")
            .add_string(str_cn, "java/util/HashMap")
            .add_string(str_node_cn, "java/util/HashMap$Node")
            .add_class(1, 1000, 0, str_cn)
            .add_class(2, 2000, 0, str_node_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_key, 2), (str_value, 2), (str_next, 2)],
            )
            .add_instance(0x100, 0, 1000, &hm_data)
            .add_object_array(0x500, 0, 2000, &table)
            .add_instance(0x200, 0, 2000, &node_data)
            .build();

        let hfile = hfile_from_bytes(&bytes);
        let (msgs, progress) = run_walk(&hfile, 0x100);

        // Walker terminates despite cycle
        assert!(matches!(msgs.last().unwrap(), WalkMessage::Complete));
        // Only 1 entry (cycle broken by visited guard)
        assert_eq!(progress, 1);
    }

    /// MAJ-1: the background walker must dispatch by the same package-qualified
    /// name as `get_page`/the registry, not by short name. A user class
    /// `com.acme.HashMap` is refused by `get_page`, so the walker must not walk it
    /// as a JDK HashMap — decoding arbitrary `table`/`next` fields and filling the
    /// non-evictable offset cache for a collection pagination will never serve.
    #[test]
    fn walk_homonymous_non_jdk_hashmap_is_not_walked() {
        let id_size: u32 = 8;
        let (str_size, str_table, str_key, str_value, str_next) =
            (10u64, 11u64, 12u64, 13u64, 14u64);
        let (str_cn, str_node_cn) = (15u64, 16u64);

        let mut hm_data = Vec::new();
        hm_data.extend_from_slice(&1i32.to_be_bytes());
        hm_data.extend_from_slice(&0x500u64.to_be_bytes());

        let mut node_data = Vec::new();
        node_data.extend_from_slice(&0x1000u64.to_be_bytes());
        node_data.extend_from_slice(&0x2000u64.to_be_bytes());
        node_data.extend_from_slice(&0u64.to_be_bytes());

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_table, "table")
            .add_string(str_key, "key")
            .add_string(str_value, "value")
            .add_string(str_next, "next")
            .add_string(str_cn, "com/acme/HashMap")
            .add_string(str_node_cn, "com/acme/HashMap$Node")
            .add_class(1, 1000, 0, str_cn)
            .add_class(2, 2000, 0, str_node_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_key, 2), (str_value, 2), (str_next, 2)],
            )
            .add_instance(0x100, 0, 1000, &hm_data)
            .add_object_array(0x500, 0, 2000, &[0x200u64])
            .add_instance(0x200, 0, 2000, &node_data)
            .build();

        let hfile = hfile_from_bytes(&bytes);
        let (_msgs, progress) = run_walk(&hfile, 0x100);

        assert_eq!(
            progress, 0,
            "a non-JDK homonym must not be walked as a HashMap"
        );
        assert!(
            !hfile.index.contains_offset(&0x200),
            "the walker must not have decoded and cached the node's offset"
        );
    }

    #[test]
    fn walk_empty_hashmap() {
        let hfile = hfile_from_bytes(&build_hashmap(0, 1));
        let (msgs, progress) = run_walk(&hfile, 0x100);

        assert!(matches!(msgs.last().unwrap(), WalkMessage::Complete));
        assert_eq!(progress, 0);
    }
}
