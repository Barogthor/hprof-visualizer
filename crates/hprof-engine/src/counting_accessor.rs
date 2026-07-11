//! Memory-crediting wrapper around the parser accessor.
//!
//! The background walker and the foreground page reads both grow the parser's
//! `instance_offsets` cache. Neither is charged to the [`MemoryCounter`] on its own,
//! so `--memory-limit` is blind to the one cache that grows unboundedly. This module
//! credits that growth by the map's capacity delta, shared by the `CountingAccessor`
//! (walker, Task 3) and the `Engine`'s own accessor impl (foreground).

use hprof_api::fxhashmap_memory_size;
use hprof_parser::PreciseIndex;

use crate::cache::MemoryCounter;

/// Runs `f`, then credits `counter` by the byte growth of the offset cache's
/// capacity that `f` caused.
///
/// The offset map is an `FxHashMap<u64, u64>`, whose footprint the project measures as
/// `fxhashmap_memory_size(capacity)`. Capacity is monotonic under insertion, so the
/// delta is ≥ 0; the initial capacity is already counted in the construction skeleton,
/// so crediting only the delta avoids double-counting.
pub(crate) fn credit_offset_delta<T>(
    index: &PreciseIndex,
    counter: &MemoryCounter,
    f: impl FnOnce() -> T,
) -> T {
    let before = fxhashmap_memory_size::<u64, u64>(index.offset_capacity());
    let out = f();
    let after = fxhashmap_memory_size::<u64, u64>(index.offset_capacity());
    counter.add(after.saturating_sub(before));
    out
}
