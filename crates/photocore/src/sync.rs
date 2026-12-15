//! Small synchronization helpers shared by the workspace crates.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Poison-tolerant locking: a panic in another thread must not make the
/// protected data unreachable, so a poisoned lock is recovered as-is.
pub trait MutexExt<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T>;
}

impl<T> MutexExt<T> for Mutex<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Rate limiter for progress callbacks: the first call is always ready,
/// later calls only after `every` has elapsed since the last ready call.
pub struct Throttle {
    every: Duration,
    last: Option<Instant>,
}

impl Throttle {
    pub fn new(every: Duration) -> Self {
        Self { every, last: None }
    }

    /// Is a call due now? A `true` starts the next interval.
    #[must_use]
    pub fn ready(&mut self) -> bool {
        let now = Instant::now();
        match self.last {
            Some(t) if now.duration_since(t) < self.every => false,
            _ => {
                self.last = Some(now);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_fires_first_then_waits() {
        let mut t = Throttle::new(Duration::from_secs(3600));
        assert!(t.ready());
        assert!(!t.ready());
        let mut z = Throttle::new(Duration::ZERO);
        assert!(z.ready() && z.ready());
    }

    #[test]
    fn lock_ok_recovers_a_poisoned_mutex() {
        let m = std::sync::Arc::new(Mutex::new(1));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(m.is_poisoned());
        assert_eq!(*m.lock_ok(), 1);
    }
}
