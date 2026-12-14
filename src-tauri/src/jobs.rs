//! Registry of background jobs that have no flag of their own in `AppState`:
//! today backup, restore and auto-enhance of several photos (analysis and
//! device import planned). One per kind at a time, each with its own
//! cancellation.
//!
//! Common rules:
//! - a job registers with [`JobRegistry::start`] and stays registered while
//!   the returned [`JobGuard`] lives (even if the job panics);
//! - before a library switch, an update or on quit, all are cancelled with
//!   [`JobRegistry::cancel_all`] and we wait for them to finish with
//!   [`JobRegistry::wait_idle`];
//! - only jobs with `confirm_quit` ask for confirmation on quit: the backup,
//!   for example, resumes by itself at the next launch.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Job kinds. Only one per kind at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)] // Analysis and DeviceImport: planned, not started yet
pub enum JobKind {
    /// Backup to a destination.
    Backup,
    /// Shared photo analysis (fingerprints for duplicates, places, search).
    Analysis,
    /// Direct import from iPhone or camera.
    DeviceImport,
    /// Restore from a backup into a new folder.
    Restore,
    /// Auto-enhance of several selected photos.
    Enhance,
}

impl JobKind {
    /// Ask for confirmation when quitting with this job running?
    fn confirm_quit(self) -> bool {
        match self {
            // They resume by themselves at the next launch.
            JobKind::Backup | JobKind::Analysis => false,
            // Each photo saves on its own: stopping midway leaves nothing half-done.
            JobKind::Enhance => false,
            // An interrupted import must be redone by the user; a restore
            // resumes, but only if the user restarts it.
            JobKind::DeviceImport | JobKind::Restore => true,
        }
    }
}

type Running = Arc<Mutex<HashMap<JobKind, Arc<AtomicBool>>>>;

#[derive(Default)]
pub struct JobRegistry {
    running: Running,
}

/// Registered job: while it lives, its kind counts as running.
pub struct JobGuard {
    kind: JobKind,
    running: Running,
    cancel: Arc<AtomicBool>,
}

#[allow(dead_code)] // `cancelled`: for the planned jobs (see JobKind)
impl JobGuard {
    /// Cancellation flag to pass to the job.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        let mut map = self.running.lock().unwrap_or_else(|p| p.into_inner());
        // Only if it is still this job (not one started later).
        if map
            .get(&self.kind)
            .is_some_and(|c| Arc::ptr_eq(c, &self.cancel))
        {
            map.remove(&self.kind);
        }
    }
}

impl JobRegistry {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<JobKind, Arc<AtomicBool>>> {
        self.running.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Registers a job; `None` if one of the same kind already exists.
    pub fn start(&self, kind: JobKind) -> Option<JobGuard> {
        let mut map = self.map();
        if map.contains_key(&kind) {
            return None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        map.insert(kind, cancel.clone());
        Some(JobGuard {
            kind,
            running: self.running.clone(),
            cancel,
        })
    }

    pub fn is_running(&self, kind: JobKind) -> bool {
        self.map().contains_key(&kind)
    }

    /// Cancels the job of that kind, if any.
    pub fn cancel(&self, kind: JobKind) {
        if let Some(c) = self.map().get(&kind) {
            c.store(true, Ordering::SeqCst);
        }
    }

    /// Cancels all running jobs.
    pub fn cancel_all(&self) {
        for c in self.map().values() {
            c.store(true, Ordering::SeqCst);
        }
    }

    /// Waits until no jobs are registered, at most `timeout`.
    /// Blocking: outside the async runtime. True if all have finished.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            if self.map().is_empty() {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for the job of that kind to finish, at most `timeout`.
    /// Blocking. True if it is gone.
    pub fn wait_kind_idle(&self, kind: JobKind, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            if !self.is_running(kind) {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Is there a job for which quitting must be confirmed?
    pub fn needs_quit_confirm(&self) -> bool {
        self.map().keys().any(|k| k.confirm_quit())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_job_per_kind_and_released_on_drop() {
        let reg = JobRegistry::default();
        let g = reg.start(JobKind::Backup).unwrap();
        assert!(reg.start(JobKind::Backup).is_none());
        // Different kinds coexist.
        let a = reg.start(JobKind::Analysis).unwrap();
        assert!(reg.is_running(JobKind::Backup));
        drop(g);
        assert!(!reg.is_running(JobKind::Backup));
        assert!(reg.start(JobKind::Backup).is_some());
        drop(a);
        assert!(reg.wait_idle(Duration::ZERO));
    }

    #[test]
    fn cancel_all_reaches_every_job_and_wait_idle_times_out() {
        let reg = JobRegistry::default();
        let b = reg.start(JobKind::Backup).unwrap();
        let d = reg.start(JobKind::DeviceImport).unwrap();
        reg.cancel_all();
        assert!(b.cancelled() && d.cancelled());
        assert!(!reg.wait_idle(Duration::from_millis(30)));
        drop((b, d));
        assert!(reg.wait_idle(Duration::from_millis(30)));
    }

    #[test]
    fn only_some_jobs_ask_before_quitting() {
        let reg = JobRegistry::default();
        let _b = reg.start(JobKind::Backup).unwrap();
        let _a = reg.start(JobKind::Analysis).unwrap();
        assert!(!reg.needs_quit_confirm());
        let _d = reg.start(JobKind::DeviceImport).unwrap();
        assert!(reg.needs_quit_confirm());
    }

    #[test]
    fn released_even_after_a_panic() {
        let reg = Arc::new(JobRegistry::default());
        let r = reg.clone();
        let _ = std::thread::spawn(move || {
            let _g = r.start(JobKind::Analysis).unwrap();
            panic!("job failed");
        })
        .join();
        assert!(!reg.is_running(JobKind::Analysis));
    }
}
