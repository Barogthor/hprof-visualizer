//! Memory budget type shared by the parser (chunked heap extraction) and the
//! engine (LRU eviction).

use std::num::NonZeroU64;

/// Memory budget for heap extraction and object caching.
///
/// Zero is not representable: a budget of `0` means *no limit*, never
/// "allocate nothing", and [`MemoryBudget::from_bytes`] folds it into
/// [`MemoryBudget::Unlimited`]. Consumers therefore never have to guess what a
/// zero budget means.
///
/// How a non-zero budget is spent is the consumer's business — see
/// `hprof-parser` for the chunking policy and its floors, and `hprof-engine`
/// for the eviction policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum MemoryBudget {
    /// No limit — the parser extracts each segment in one pass and the engine
    /// never evicts.
    #[default]
    Unlimited,
    /// A positive budget in bytes. A value below the parser's chunking
    /// floor is silently raised to it rather than rejected.
    Bytes(NonZeroU64),
}

impl MemoryBudget {
    /// Builds a budget from a raw byte count. `0` maps to
    /// [`Unlimited`](MemoryBudget::Unlimited).
    ///
    /// This is the only way to build a [`Bytes`](MemoryBudget::Bytes) variant
    /// from an untrusted `u64` (a CLI flag, a config file, a computed ratio).
    pub fn from_bytes(n: u64) -> Self {
        match NonZeroU64::new(n) {
            Some(nz) => Self::Bytes(nz),
            None => Self::Unlimited,
        }
    }

    /// Returns the byte value if set, or `None` for
    /// [`Unlimited`](MemoryBudget::Unlimited).
    ///
    /// Never returns `Some(0)`.
    pub fn bytes(&self) -> Option<u64> {
        match self {
            Self::Unlimited => None,
            Self::Bytes(b) => Some(b.get()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_unlimited() {
        assert_eq!(MemoryBudget::default(), MemoryBudget::Unlimited);
    }

    #[test]
    fn unlimited_bytes_is_none() {
        assert_eq!(MemoryBudget::Unlimited.bytes(), None);
    }

    #[test]
    fn from_bytes_nonzero_is_bytes() {
        assert_eq!(MemoryBudget::from_bytes(1024).bytes(), Some(1024));
    }

    #[test]
    fn from_bytes_zero_is_unlimited() {
        assert_eq!(MemoryBudget::from_bytes(0), MemoryBudget::Unlimited);
        assert_eq!(MemoryBudget::from_bytes(0).bytes(), None);
    }

    #[test]
    fn from_bytes_one_is_not_unlimited() {
        assert_eq!(MemoryBudget::from_bytes(1).bytes(), Some(1));
    }

    #[test]
    fn from_bytes_max_roundtrips() {
        assert_eq!(MemoryBudget::from_bytes(u64::MAX).bytes(), Some(u64::MAX));
    }

    #[test]
    fn copy_and_clone() {
        let a = MemoryBudget::from_bytes(42);
        let b = a;
        assert_eq!(a, b);
    }
}
