//! Registro dei lavori in sottofondo che non hanno un flag proprio in
//! `AppState`: oggi copia di sicurezza, ripristino e miglioramento
//! automatico di più foto (analisi e import da dispositivo previsti). Uno
//! per tipo alla volta, ognuno con il suo annullamento.
//!
//! Regole comuni:
//! - un lavoro si registra con [`JobRegistry::start`] e resta registrato
//!   finché vive il [`JobGuard`] restituito (anche se il lavoro va in panic);
//! - prima di un cambio di libreria, di un aggiornamento o all'uscita si
//!   annullano tutti con [`JobRegistry::cancel_all`] e si aspetta che finiscano
//!   con [`JobRegistry::wait_idle`];
//! - solo i lavori con `confirm_quit` chiedono conferma all'uscita: la copia
//!   di sicurezza, per esempio, riprende da sola alla prossima apertura.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Tipi di lavoro. Uno solo per tipo alla volta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)] // Analysis e DeviceImport: previsti, non ancora avviati
pub enum JobKind {
    /// Copia di sicurezza verso una destinazione.
    Backup,
    /// Analisi comune delle foto (impronte per i doppioni, luoghi, ricerca).
    Analysis,
    /// Import diretto da iPhone o fotocamera.
    DeviceImport,
    /// Ripristino da una copia di sicurezza in una cartella nuova.
    Restore,
    /// Miglioramento automatico di più foto scelte.
    Enhance,
}

impl JobKind {
    /// All'uscita con questo lavoro in corso si chiede conferma?
    fn confirm_quit(self) -> bool {
        match self {
            // Riprendono da soli alla prossima apertura.
            JobKind::Backup | JobKind::Analysis => false,
            // Ogni foto si salva da sé: fermarsi a metà non lascia niente a metà.
            JobKind::Enhance => false,
            // Un import interrotto va rifatto dall'utente; un ripristino
            // riprende, ma solo se l'utente lo rilancia.
            JobKind::DeviceImport | JobKind::Restore => true,
        }
    }
}

type Running = Arc<Mutex<HashMap<JobKind, Arc<AtomicBool>>>>;

#[derive(Default)]
pub struct JobRegistry {
    running: Running,
}

/// Lavoro registrato: finché vive, il tipo risulta in corso.
pub struct JobGuard {
    kind: JobKind,
    running: Running,
    cancel: Arc<AtomicBool>,
}

#[allow(dead_code)] // `cancelled`: per i lavori previsti (vedi JobKind)
impl JobGuard {
    /// Flag di annullamento da passare al lavoro.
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
        // Solo se è ancora questo lavoro (non uno partito dopo).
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

    /// Registra un lavoro; `None` se ce n'è già uno dello stesso tipo.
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

    /// Annulla il lavoro di quel tipo, se c'è.
    pub fn cancel(&self, kind: JobKind) {
        if let Some(c) = self.map().get(&kind) {
            c.store(true, Ordering::SeqCst);
        }
    }

    /// Annulla tutti i lavori in corso.
    pub fn cancel_all(&self) {
        for c in self.map().values() {
            c.store(true, Ordering::SeqCst);
        }
    }

    /// Aspetta che non ci siano più lavori registrati, al massimo `timeout`.
    /// Bloccante: fuori dal runtime async. Vero se tutti hanno finito.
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

    /// Aspetta che finisca il lavoro di quel tipo, al massimo `timeout`.
    /// Bloccante. Vero se non c'è più.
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

    /// C'è un lavoro per cui l'uscita va confermata?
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
        // Tipi diversi convivono.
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
            panic!("lavoro fallito");
        })
        .join();
        assert!(!reg.is_running(JobKind::Analysis));
    }
}
