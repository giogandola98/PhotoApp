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
