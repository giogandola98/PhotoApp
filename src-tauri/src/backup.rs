//! Copia di sicurezza nell'app: pianificazione in sottofondo e comandi per
//! l'interfaccia. Il motore è nel crate `photobackup`.
//!
//! Quando parte un giro (solo con l'app aperta, una destinazione alla volta):
//! - dopo la manutenzione all'apertura e dopo ogni import;
//! - ogni 15 minuti;
//! - quando la destinazione torna raggiungibile (controllo ogni 60 secondi);
//! - su richiesta ("Copia ora").
//!
//! Dopo un errore si riprova con attese che raddoppiano (fino a un'ora).

use crate::jobs::JobKind;
use crate::{blocking, AppState, R};
use photobackup::engine::Phase;
use photobackup::{Destination, FsRemote, Options, Outcome, Remote, State};
use photocore::{tr, Library};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// Intervallo tra due giri riusciti.
const EVERY: Duration = Duration::from_secs(15 * 60);
/// Controllo della raggiungibilità delle destinazioni.
const TICK: Duration = Duration::from_secs(60);
/// Attesa massima dopo errori ripetuti.
const MAX_BACKOFF: Duration = Duration::from_secs(3600);
/// Oltre questi giorni senza una copia completa si avvisa, oltre gli altri
/// l'avviso diventa un allarme.
const WARN_DAYS: i64 = 7;
const ALARM_DAYS: i64 = 30;

#[derive(Default)]
struct Sched {
    /// Libreria a cui si riferiscono i dati qui sotto.
    root: Option<PathBuf>,
    /// Giri chiesti dall'utente, con le sue conferme.
    forced: HashMap<String, Options>,
    /// Giro di tutte le destinazioni appena possibile (dopo un import).
    soon: bool,
    reachable: HashMap<String, bool>,
    last_try: HashMap<String, Instant>,
    /// Un'altra installazione scrive su queste destinazioni: serve conferma.
    take_over: HashMap<String, i64>,
    /// Giro in corso: destinazione e avanzamento.
    running: Option<(String, photobackup::Progress)>,
}

#[derive(Default)]
pub struct Scheduler {
    inner: Mutex<Sched>,
    wake: Condvar,
}

impl Scheduler {
    fn lock(&self) -> std::sync::MutexGuard<'_, Sched> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Giro di tutte le destinazioni appena possibile (dopo un import o la
    /// manutenzione all'apertura).
    pub fn soon(&self) {
        self.lock().soon = true;
        self.wake.notify_all();
    }

    fn force(&self, id: &str, opts: Options) {
        self.lock().forced.insert(id.to_string(), opts);
        self.wake.notify_all();
    }
}

/// Destinazione con lo stato che l'interfaccia mostra.
#[derive(Serialize)]
pub struct DestView {
    #[serde(flatten)]
    dest: Destination,
    /// `None` = non ancora controllata.
    reachable: Option<bool>,
    running: bool,
    /// Altra installazione sulla stessa copia: data del suo ultimo giro.
    take_over: Option<i64>,
    /// "ok", "warn" (più di 7 giorni), "alarm" (più di 30 o mai).
    age: &'static str,
}

fn age_level(d: &Destination, now: i64) -> &'static str {
    let since = d.last_ok.unwrap_or(d.created_at);
    let days = (now - since) / 86_400;
    if days >= ALARM_DAYS {
        "alarm"
    } else if days >= WARN_DAYS || (d.last_ok.is_none() && now - d.created_at > 86_400) {
        "warn"
    } else {
        "ok"
    }
}

fn remote_for(d: &Destination) -> anyhow::Result<Box<dyn Remote>> {
    match d.kind.as_str() {
        "folder" => {
            let p = d
                .folder()
                .ok_or_else(|| anyhow::anyhow!("destinazione senza cartella"))?;
            Ok(Box::new(FsRemote::new(p)))
        }
        k => anyhow::bail!("tipo di destinazione sconosciuto: {k}"),
    }
}

/// Avanzamento per l'interfaccia (evento "backup-progress").
#[derive(Clone, Serialize)]
struct ProgressEvent {
    dest: String,
    phase: Phase,
    done: u64,
    total: u64,
    bytes: u64,
}

/// Attesa prima di riprovare una destinazione.
fn interval(d: &Destination) -> Duration {
    if d.failures <= 0 {
        return EVERY;
    }
    let exp = (d.failures - 1).clamp(0, 10) as u32;
    (TICK * 2u32.pow(exp)).min(MAX_BACKOFF)
}

/// Avvia il thread di pianificazione (una volta, all'avvio dell'app).
pub fn start(app: &AppHandle) {
    let app = app.clone();
    std::thread::Builder::new()
        .name("copia-di-sicurezza".into())
        .spawn(move || loop {
            {
                let state = app.state::<AppState>();
                let s = state.backup.lock();
                let pending = s.soon || !s.forced.is_empty();
                if !pending {
                    let _ = state.backup.wake.wait_timeout(s, TICK);
                }
            }
            tick(&app);
        })
        .expect("thread della copia di sicurezza");
}

fn tick(app: &AppHandle) {
    let state = app.state::<AppState>();
    let lib = match state.lib_opt() {
        Some(l) if !l.is_closed() && !state.switching.load(std::sync::atomic::Ordering::SeqCst) => {
            l
        }
        _ => return,
    };
    {
        let mut s = state.backup.lock();
        if s.root.as_deref() != Some(lib.root.as_path()) {
            *s = Sched {
                root: Some(lib.root.clone()),
                ..Default::default()
            };
        }
    }
    let st = match State::open(&lib.root) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("stato della copia di sicurezza non apribile: {e:#}");
            return;
        }
    };
    let dests = match st.destinations() {
        Ok(d) => d,
        Err(e) => {
            log::warn!("destinazioni della copia di sicurezza: {e:#}");
            return;
        }
    };
    let soon = std::mem::take(&mut state.backup.lock().soon);
    let mut changed = false;
    for d in dests {
        if lib.is_closed() {
            return;
        }
        let forced = state.backup.lock().forced.remove(&d.id);
        if !d.enabled && forced.is_none() {
            continue;
        }
        let remote = match remote_for(&d) {
            Ok(r) => r,
            Err(e) => {
                log::warn!("{}: {e:#}", d.name);
                continue;
            }
        };
        let reachable = remote.probe().is_ok();
        let (was, last_try) = {
            let mut s = state.backup.lock();
            (
                s.reachable.insert(d.id.clone(), reachable),
                s.last_try.get(&d.id).copied(),
            )
        };
        changed |= was != Some(reachable);
        if !reachable {
            continue;
        }
        let due = forced.is_some()
            || soon
            || was == Some(false)
            || last_try.is_none_or(|t| t.elapsed() >= interval(&d));
        if !due {
            continue;
        }
        let opts = forced.unwrap_or_default();
        run_one(app, &lib, &st, &d, remote.as_ref(), opts);
        changed = true;
    }
    if changed {
        let _ = app.emit("backup-status", ());
    }
    crate::menu::set_backup_status(app, &status_line(&lib));
}

fn run_one(
    app: &AppHandle,
    lib: &Arc<Library>,
    st: &State,
    d: &Destination,
    remote: &dyn Remote,
    opts: Options,
) {
    let state = app.state::<AppState>();
    let Some(job) = state.jobs.start(JobKind::Backup) else {
        return;
    };
    {
        let mut s = state.backup.lock();
        s.last_try.insert(d.id.clone(), Instant::now());
        s.running = Some((
            d.id.clone(),
            photobackup::Progress {
                phase: Phase::Snapshot,
                done: 0,
                total: 0,
                bytes: 0,
            },
        ));
    }
    let _ = app.emit("backup-status", ());
    let cancel = job.cancel_flag();
    let mut last = Instant::now() - Duration::from_secs(1);
    let res = photobackup::run(lib, st, d, remote, opts, &cancel, &mut |p| {
        state.backup.lock().running = Some((d.id.clone(), p.clone()));
        if last.elapsed() >= Duration::from_millis(500) {
            last = Instant::now();
            let _ = app.emit(
                "backup-progress",
                ProgressEvent {
                    dest: d.id.clone(),
                    phase: p.phase,
                    done: p.done,
                    total: p.total,
                    bytes: p.bytes,
                },
            );
        }
    });
    let mut s = state.backup.lock();
    s.running = None;
    s.take_over.remove(&d.id);
    match res {
        Ok(Outcome::Complete(r)) => {
            log::info!(
                "copia di sicurezza {}: {} originali, {} byte, {} eliminati",
                d.name,
                r.uploaded,
                r.bytes,
                r.deleted
            );
            if !r.damaged.is_empty() {
                let _ = app.emit(
                    "library-warning",
                    tr!(BackupDamaged, count = r.damaged.len()),
                );
            }
        }
        Ok(Outcome::Cancelled(_)) => log::info!("copia di sicurezza {} interrotta", d.name),
        Ok(Outcome::NeedsTakeOver { updated_at }) => {
            s.take_over.insert(d.id.clone(), updated_at);
        }
        Err(e) => log::warn!("copia di sicurezza {}: {e:#}", d.name),
    }
}

/// Riga di stato per il menu Opzioni.
fn status_line(lib: &Library) -> String {
    let Ok(st) = State::open(&lib.root) else {
        return tr!(BackupStatusOff).to_string();
    };
    let dests: Vec<Destination> = st
        .destinations()
        .unwrap_or_default()
        .into_iter()
        .filter(|d| d.enabled)
        .collect();
    if dests.is_empty() {
        return tr!(BackupStatusOff).to_string();
    }
    // La destinazione copiata meno di recente.
    match dests.iter().map(|d| d.last_ok).min().flatten() {
        Some(t) => {
            let when = chrono::DateTime::from_timestamp(t, 0)
                .map(|d| {
                    d.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            tr!(BackupStatusLast, when = when).to_string()
        }
        None => tr!(BackupStatusNever).to_string(),
    }
}

/// Cartella della copia dentro `parent`: `<Nome della libreria>.photoapp`,
/// oppure la copia di questa libreria già presente, oppure un nome libero.
fn mirror_dir(parent: &Path, lib: &Library, library_id: &str) -> anyhow::Result<PathBuf> {
    let stem = lib
        .root
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "PhotoApp".into());
    for i in 1..=20 {
        let name = if i == 1 {
            format!("{stem}.photoapp")
        } else {
            format!("{stem} ({i}).photoapp")
        };
        let dir = parent.join(name);
        if !dir.exists() {
            return Ok(dir);
        }
        let marker = dir.join(photobackup::engine::MARKER);
        let ours = std::fs::read(&marker)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .is_some_and(|m| m["library_id"] == library_id);
        if ours {
            return Ok(dir);
        }
    }
    anyhow::bail!(tr!(BackupNoName))
}

fn views(app: &AppHandle, lib: &Library) -> anyhow::Result<Vec<DestView>> {
    let st = State::open(&lib.root)?;
    let state = app.state::<AppState>();
    let s = state.backup.lock();
    let now = photobackup::state::now();
    Ok(st
        .destinations()?
        .into_iter()
        .map(|d| DestView {
            reachable: s.reachable.get(&d.id).copied(),
            running: s.running.as_ref().is_some_and(|(id, _)| *id == d.id),
            take_over: s.take_over.get(&d.id).copied(),
            age: age_level(&d, now),
            dest: d,
        })
        .collect())
}

#[tauri::command]
pub async fn backup_destinations(app: AppHandle) -> R<Vec<DestView>> {
    let lib = app.state::<AppState>().lib()?;
    blocking(move || views(&app, &lib)).await
}

/// Aggiunge una cartella (disco esterno, NAS, cartella sincronizzata dal
/// cloud) come destinazione: la copia va in `<cartella>/<Nome>.photoapp`.
#[tauri::command]
pub async fn backup_add_folder(app: AppHandle, path: String) -> R<Vec<DestView>> {
    let lib = app.state::<AppState>().lib()?;
    let res = blocking({
        let app = app.clone();
        move || {
            let parent = std::fs::canonicalize(&path)?;
            anyhow::ensure!(parent.is_dir(), tr!(BackupNotAFolder));
            let root = std::fs::canonicalize(&lib.root)?;
            // Mai dentro la libreria (la copia finirebbe nella copia), né la
            // libreria dentro la copia.
            anyhow::ensure!(!parent.starts_with(&root), tr!(BackupInsideLibrary));
            let library_id = lib.reader().library_id()?;
            let dir = mirror_dir(&parent, &lib, &library_id)?;
            let st = State::open(&lib.root)?;
            let cfg = serde_json::json!({ "path": dir });
            if !st.destinations()?.iter().any(|d| d.config == cfg) {
                let name = parent
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| parent.display().to_string());
                st.add_destination(
                    "folder",
                    &name,
                    &cfg,
                    photobackup::cloud::looks_cloud_synced(&parent),
                )?;
            }
            views(&app, &lib)
        }
    })
    .await;
    app.state::<AppState>().backup.soon();
    res
}

/// Toglie la destinazione dall'elenco; la copia resta dov'è.
#[tauri::command]
pub async fn backup_remove(app: AppHandle, id: String) -> R<Vec<DestView>> {
    let state = app.state::<AppState>();
    let lib = state.lib()?;
    // Se è in corso un giro su questa destinazione, si ferma prima.
    let running = state
        .backup
        .lock()
        .running
        .as_ref()
        .is_some_and(|(d, _)| *d == id);
    if running {
        state.jobs.cancel(JobKind::Backup);
    }
    blocking(move || {
        if running {
            app.state::<AppState>()
                .jobs
                .wait_idle(Duration::from_secs(30));
        }
        State::open(&lib.root)?.remove_destination(&id)?;
        views(&app, &lib)
    })
    .await
}

#[tauri::command]
pub async fn backup_set_enabled(app: AppHandle, id: String, enabled: bool) -> R<Vec<DestView>> {
    let lib = app.state::<AppState>().lib()?;
    if !enabled {
        let state = app.state::<AppState>();
        if state
            .backup
            .lock()
            .running
            .as_ref()
            .is_some_and(|(d, _)| *d == id)
        {
            state.jobs.cancel(JobKind::Backup);
        }
    }
    blocking(move || {
        State::open(&lib.root)?.set_enabled(&id, enabled)?;
        views(&app, &lib)
    })
    .await
}

#[tauri::command]
pub async fn backup_set_cloud(app: AppHandle, id: String, cloud: bool) -> R<Vec<DestView>> {
    let lib = app.state::<AppState>().lib()?;
    blocking(move || {
        State::open(&lib.root)?.set_cloud(&id, cloud)?;
        views(&app, &lib)
    })
    .await
}

/// "Copia ora": un giro subito (tutte le destinazioni se `id` manca), con
/// le conferme date dall'utente (subentro, eliminazioni sospese).
#[tauri::command]
pub fn backup_run_now(
    app: AppHandle,
    id: Option<String>,
    take_over: bool,
    confirm_deletes: bool,
) -> R<()> {
    let state = app.state::<AppState>();
    let lib = state.lib()?;
    let opts = Options {
        take_over,
        confirm_deletes,
    };
    match id {
        Some(id) => state.backup.force(&id, opts),
        None => {
            let st = State::open(&lib.root).map_err(crate::e)?;
            for d in st.destinations().map_err(crate::e)? {
                if d.enabled {
                    state.backup.force(&d.id, Options::default());
                }
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub fn backup_cancel(app: AppHandle) {
    app.state::<AppState>().jobs.cancel(JobKind::Backup);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dest(failures: i64, last_ok: Option<i64>, created_at: i64) -> Destination {
        Destination {
            id: "d".into(),
            kind: "folder".into(),
            name: "D".into(),
            config: serde_json::json!({}),
            cloud: false,
            enabled: true,
            created_at,
            last_ok,
            last_error: None,
            last_error_at: None,
            failures,
            remaining: None,
            pending_deletes: 0,
        }
    }

    #[test]
    fn retries_back_off_up_to_an_hour() {
        assert_eq!(interval(&dest(0, None, 0)), EVERY);
        assert_eq!(interval(&dest(1, None, 0)), TICK);
        assert_eq!(interval(&dest(3, None, 0)), TICK * 4);
        assert_eq!(interval(&dest(50, None, 0)), MAX_BACKOFF);
    }

    #[test]
    fn stale_copies_warn_then_alarm() {
        let day = 86_400;
        let now = 100 * day;
        assert_eq!(age_level(&dest(0, Some(now - day), 0), now), "ok");
        assert_eq!(age_level(&dest(0, Some(now - 8 * day), 0), now), "warn");
        assert_eq!(age_level(&dest(0, Some(now - 31 * day), 0), now), "alarm");
        // Mai riuscita: avviso dopo un giorno, allarme dopo 30.
        assert_eq!(age_level(&dest(0, None, now - 3600), now), "ok");
        assert_eq!(age_level(&dest(0, None, now - 2 * day), now), "warn");
        assert_eq!(age_level(&dest(0, None, now - 40 * day), now), "alarm");
    }
}
