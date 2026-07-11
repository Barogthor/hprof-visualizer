//! Cross-platform system memory detection for automatic
//! budget calculation.

use crate::runtime_warning::RuntimeWarning;

/// Auto-calculated budget with an optional warning if detection failed.
///
/// Returns `(total / 2, None)` when physical memory is detected, or the
/// 512 MB fallback paired with a [`RuntimeWarning::MemoryDetectionFailed`]
/// when `detect_total_memory()` returns 0 (containers, broken cgroups). The
/// warning is returned rather than printed because `auto_budget` runs before
/// the engine's warning store exists (see `Engine::from_file`).
pub fn auto_budget() -> (u64, Option<RuntimeWarning>) {
    budget_from_total(detect_total_memory())
}

/// Pure budget decision from a total-memory reading. Extracted for testing.
fn budget_from_total(total: u64) -> (u64, Option<RuntimeWarning>) {
    const FALLBACK: u64 = 512 * 1024 * 1024;
    if total == 0 {
        return (
            FALLBACK,
            Some(RuntimeWarning::MemoryDetectionFailed {
                fallback_bytes: FALLBACK,
            }),
        );
    }
    (total / 2, None)
}

/// Returns total physical memory in bytes.
///
/// Uses `sysinfo::System` with `refresh_memory()`.
/// Returns 0 on platforms where detection fails.
fn detect_total_memory() -> u64 {
    use sysinfo::System;
    let mut sys = System::new();
    sys.refresh_memory();
    sys.total_memory()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_budget_returns_half_of_total() {
        let (budget, _) = auto_budget();
        let total = detect_total_memory();
        if total > 0 {
            assert_eq!(budget, total / 2);
        } else {
            assert_eq!(budget, 512 * 1024 * 1024);
        }
    }

    #[test]
    fn auto_budget_is_reasonable() {
        let (budget, _) = auto_budget();
        // At least 256 MB on any dev machine
        assert!(budget >= 256 * 1024 * 1024, "budget {budget} too low");
        // Under 1 TB
        assert!(
            budget < 1024 * 1024 * 1024 * 1024,
            "budget {budget} unreasonably high"
        );
    }

    #[test]
    fn budget_from_total_zero_returns_fallback_and_warning() {
        let (budget, warn) = budget_from_total(0);
        assert_eq!(budget, 512 * 1024 * 1024);
        assert_eq!(
            warn,
            Some(
                crate::runtime_warning::RuntimeWarning::MemoryDetectionFailed {
                    fallback_bytes: 512 * 1024 * 1024,
                }
            )
        );
    }

    #[test]
    fn budget_from_total_nonzero_halves_and_no_warning() {
        let (budget, warn) = budget_from_total(8 * 1024 * 1024 * 1024);
        assert_eq!(budget, 4 * 1024 * 1024 * 1024);
        assert!(warn.is_none());
    }
}
