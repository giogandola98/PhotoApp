//! Small synchronization helpers shared by the workspace crates.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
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

/// Poison-tolerant `RwLock`, same policy as [`MutexExt`].
pub trait RwLockExt<T> {
    fn read_ok(&self) -> RwLockReadGuard<'_, T>;
    fn write_ok(&self) -> RwLockWriteGuard<'_, T>;
}

impl<T> RwLockExt<T> for RwLock<T> {
    fn read_ok(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_ok(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|e| e.into_inner())
    }
}

/// Poison-tolerant `Condvar` wait, same policy as [`MutexExt`].
pub trait CondvarExt {
    fn wait_ok<'a, T>(&self, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T>;
}

impl CondvarExt for Condvar {
    fn wait_ok<'a, T>(&self, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        self.wait(guard).unwrap_or_else(|e| e.into_inner())
    }
}

/// Runs `f`, turning a panic into the generic "internal error" (translated):
/// a panic on one item (odd file, decoder, external library) becomes an
/// error of that item instead of taking down the whole operation.
pub fn guarded<T>(f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(anyhow::anyhow!(crate::tr!(InternalError))))
}

/// Runs `f`, falling back to `T::default()` on a panic: for best-effort
/// readers (metadata) whose absence is not an error.
pub fn guarded_or_default<T: Default>(f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_default()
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
    fn wait_ok_survives_a_poisoned_mutex() {
        use std::sync::{Arc, Condvar};
        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let p = pair.clone();
        let _ = std::thread::spawn(move || {
            let _g = p.0.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(pair.0.is_poisoned());
        let p = pair.clone();
        let t = std::thread::spawn(move || {
            *p.0.lock_ok() = true;
            p.1.notify_all();
        });
        let mut g = pair.0.lock_ok();
        while !*g {
            g = pair.1.wait_ok(g);
        }
        drop(g);
        t.join().unwrap();
    }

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

    #[test]
    fn rwlock_ok_recovers_a_poisoned_lock() {
        let l = std::sync::Arc::new(RwLock::new(1));
        let l2 = l.clone();
        let _ = std::thread::spawn(move || {
            let _g = l2.write().unwrap();
            panic!("poison");
        })
        .join();
        assert!(l.is_poisoned());
        assert_eq!(*l.read_ok(), 1);
        *l.write_ok() = 2;
        assert_eq!(*l.read_ok(), 2);
    }

    #[test]
    fn guarded_turns_a_panic_into_an_error() {
        assert_eq!(guarded(|| Ok(3)).unwrap(), 3);
        assert!(guarded::<()>(|| Err(anyhow::anyhow!("x"))).is_err());
        let err = guarded::<()>(|| panic!("boom")).unwrap_err();
        assert_eq!(err.to_string(), crate::tr!(InternalError));
        assert_eq!(guarded_or_default(|| 5), 5);
        assert_eq!(guarded_or_default::<i32>(|| panic!("boom")), 0);
    }
}
