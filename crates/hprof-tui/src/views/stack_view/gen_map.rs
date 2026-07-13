//! Generation-tracked collection wrappers for [`ExpansionRegistry`].
//!
//! [`GenMap`] and [`GenSet`] wrap a `HashMap`/`HashSet` and bump a private
//! `u64` generation counter on **every** mutation. Callers memoize derived
//! views (e.g. `flat_items`) keyed on the summed generation, and a bump
//! guarantees the memo is invalidated.
//!
//! Read access is transparent via [`Deref`] to the inner collection; there is
//! deliberately **no** `DerefMut`. Every mutation must therefore go through one
//! of the inherent bumping methods here — any new mutating call site fails to
//! compile until it is routed through a bumping method. This is the
//! compiler-checked guard against a mutation silently leaving the generation
//! (and thus the memo) stale (the R1 correctness fix).

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::ops::Deref;

/// A `HashMap` that bumps [`generation`](GenMap::generation) on every mutation.
///
/// Reads go through [`Deref`] to the inner `HashMap`; mutations must use the
/// inherent bumping methods (`insert`/`remove`/`get_mut`/`retain`).
pub(crate) struct GenMap<K, V> {
    inner: HashMap<K, V>,
    generation: u64,
}

impl<K, V> GenMap<K, V> {
    /// Creates an empty map with generation `0`.
    pub(crate) fn new() -> Self {
        Self {
            inner: HashMap::new(),
            generation: 0,
        }
    }

    /// Current mutation generation, bumped by every mutator.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Borrows the inner `HashMap` for use where a `&HashMap` is required.
    pub(crate) fn as_map(&self) -> &HashMap<K, V> {
        &self.inner
    }
}

impl<K: Eq + Hash, V> GenMap<K, V> {
    /// Inserts `(k, v)`, bumping the generation. Returns the previous value.
    pub(crate) fn insert(&mut self, k: K, v: V) -> Option<V> {
        self.generation += 1;
        self.inner.insert(k, v)
    }

    /// Removes the entry for `k`, bumping the generation.
    pub(crate) fn remove(&mut self, k: &K) -> Option<V> {
        self.generation += 1;
        self.inner.remove(k)
    }

    /// Mutable access to the value for `k`, bumping the generation eagerly
    /// (conservatively invalidating the memo even if the caller only reads).
    pub(crate) fn get_mut(&mut self, k: &K) -> Option<&mut V> {
        self.generation += 1;
        self.inner.get_mut(k)
    }

    /// Retains only entries for which `f` returns `true`, bumping the
    /// generation.
    pub(crate) fn retain(&mut self, f: impl FnMut(&K, &mut V) -> bool) {
        self.generation += 1;
        self.inner.retain(f);
    }
}

impl<K, V> Deref for GenMap<K, V> {
    type Target = HashMap<K, V>;

    fn deref(&self) -> &HashMap<K, V> {
        &self.inner
    }
}

impl<K, V> Default for GenMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

/// A `HashSet` that bumps [`generation`](GenSet::generation) on every mutation.
///
/// Reads go through [`Deref`] to the inner `HashSet`; mutations must use the
/// inherent bumping methods (`insert`/`remove`/`retain`).
pub(crate) struct GenSet<T> {
    inner: HashSet<T>,
    generation: u64,
}

impl<T> GenSet<T> {
    /// Creates an empty set with generation `0`.
    pub(crate) fn new() -> Self {
        Self {
            inner: HashSet::new(),
            generation: 0,
        }
    }

    /// Current mutation generation, bumped by every mutator.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Borrows the inner `HashSet` for use where a `&HashSet` is required.
    pub(crate) fn as_set(&self) -> &HashSet<T> {
        &self.inner
    }
}

impl<T: Eq + Hash> GenSet<T> {
    /// Inserts `t`, bumping the generation. Returns `true` if newly inserted.
    pub(crate) fn insert(&mut self, t: T) -> bool {
        self.generation += 1;
        self.inner.insert(t)
    }

    /// Removes `t`, bumping the generation. Returns `true` if it was present.
    pub(crate) fn remove(&mut self, t: &T) -> bool {
        self.generation += 1;
        self.inner.remove(t)
    }

    /// Retains only elements for which `f` returns `true`, bumping the
    /// generation.
    pub(crate) fn retain(&mut self, f: impl FnMut(&T) -> bool) {
        self.generation += 1;
        self.inner.retain(f);
    }
}

impl<T> Deref for GenSet<T> {
    type Target = HashSet<T>;

    fn deref(&self) -> &HashSet<T> {
        &self.inner
    }
}

impl<T> Default for GenSet<T> {
    fn default() -> Self {
        Self::new()
    }
}
