//! Extension trait for `Mutex` with poison recovery.

use std::sync::{Mutex, MutexGuard};

/// Extension trait that provides poison-recovering
/// lock acquisition.
pub(crate) trait MutexExt<T> {
    /// Acquires the mutex, recovering from poison if
    /// another thread panicked while holding it.
    fn lock_or_recover(&self) -> MutexGuard<'_, T>;
}

impl<T> MutexExt<T> for Mutex<T> {
    fn lock_or_recover(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn lock_or_recover_normal_access() {
        let m = Mutex::new(42);
        let guard = m.lock_or_recover();
        assert_eq!(*guard, 42);
    }

    #[test]
    fn lock_or_recover_after_poison() {
        let m = Arc::new(Mutex::new(42));
        let m2 = Arc::clone(&m);

        let _ = std::thread::spawn(move || {
            let mut g = m2.lock().unwrap();
            *g = 99;
            panic!("intentional panic to poison mutex");
        })
        .join();

        // Mutex is poisoned, but lock_or_recover recovers
        let guard = m.lock_or_recover();
        assert_eq!(*guard, 99);
    }
}
