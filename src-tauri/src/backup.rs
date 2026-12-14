//! Copia di sicurezza nell'app: pianificazione in sottofondo e comandi per
//! l'interfaccia. Il motore è nel crate `photobackup`.
//!
//! Quando parte un giro (solo con l'app aperta, una destinazione alla volta):
//! - dopo la manutenzione all'apertura e dopo ogni import;
//! - ogni 15 minuti (se il catalogo non è cambiato il giro è breve: niente
//!   copia del catalogo, solo le copie di lavoro e le eliminazioni);
//! - quando un disco torna raggiungibile (controllo ogni 60 secondi; le
//!   destinazioni in rete, come S3, si controllano solo prima di un giro);
//! - su richiesta ("Copia ora").
//!
//! Dopo un errore si riprova con attese che raddoppiano (fino a un'ora).

use crate::jobs::JobKind;
use crate::{blocking, AppState, R};
use photobackup::engine::Phase;
use crate::keychain::Keychain;
use photobackup::connect::{self, SecretKind, Secrets};
use photobackup::secrecy::SecretString;
use photobackup::{Destination, FsRemote, Layout, Options, Outcome, Remote, RunEnd, State};
use photocore::{tr, Library};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// Intervallo tra due giri riusciti.
const EVERY: Duration = Duration::from_secs(15 * 60);
/// Controllo della raggiungibilità delle destinazioni.
const TICK: Duration = Duration::from_secs(60);
/// Attesa massima dopo errori ripetuti.
const MAX_BACKOFF: Duration = Duration::from_secs(3600);
/// Una destinazione che non risponde entro questo tempo (condivisione di
/// rete bloccata) conta come non raggiungibile.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Attesa prima di riprovare una richiesta rimandata (un altro lavoro in
/// corso).
const RETRY_SOON: Duration = Duration::from_secs(5);
/// Da questi giorni senza una copia completa si avvisa, da questi altri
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
    /// Destinazioni con un controllo di raggiungibilità ancora in corso
    /// (bloccato oltre `PROBE_TIMEOUT`): non se ne avvia un altro.
    probing: HashSet<String>,
    /// Giro in corso.
    running: Option<Running>,
    /// Destinazioni in rimozione: nessun giro vi parte.
    removing: HashSet<String>,
    /// Ultimo testo messo nel menu (si riscrive solo se cambia).
    menu_text: String,
}

/// Giro in corso: destinazione e avanzamento.
struct Running {
    dest: String,
    progress: photobackup::Progress,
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
        let mut s = self.lock();
        // Due richieste per la stessa destinazione: le conferme si sommano.
        let o = s.forced.entry(id.to_string()).or_default();
        o.take_over |= opts.take_over;
        o.restart |= opts.restart;
        o.confirm_deletes |= opts.confirm_deletes;
        drop(s);
        self.wake.notify_all();
    }

    fn running_dest(&self) -> Option<String> {
        self.lock().running.as_ref().map(|r| r.dest.clone())
    }
}

/// Livello dell'avviso sull'età della copia.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Age {
    Ok,
    /// Da 7 giorni senza copia completa (o da 1 se non ce n'è mai stata una).
    Warn,
    /// Da 30 giorni (dall'ultima copia completa, o dall'aggiunta della
    /// destinazione se non ce n'è mai stata una).
    Alarm,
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
    age: Age,
}

fn age_level(d: &Destination, now: i64) -> Age {
    let since = d.last_ok.unwrap_or(d.created_at);
    let days = (now - since) / 86_400;
    if days >= ALARM_DAYS {
        Age::Alarm
    } else if days >= WARN_DAYS || (d.last_ok.is_none() && now - d.created_at > 86_400) {
        Age::Warn
    } else {
        Age::Ok
    }
}

/// Destinazione in rete: il controllo di raggiungibilità costa una
/// richiesta, e si fa solo quando un giro è dovuto.
fn is_network(d: &Destination) -> bool {
    d.kind == connect::S3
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

/// Avvia il thread di pianificazione (una volta, all'avvio dell'app). Se
/// non parte l'app funziona lo stesso, senza copia in sottofondo.
pub fn start(app: &AppHandle) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("copia-di-sicurezza".into())
        .spawn(move || {
            let mut retry = false;
            loop {
                {
                    let state = app.state::<AppState>();
                    let s = state.backup.lock();
                    let pending = s.soon || !s.forced.is_empty();
                    // Attesa breve se c'è una richiesta rimandata, nessuna
                    // per una richiesta nuova, un minuto altrimenti.
                    let wait = if retry {
                        Some(RETRY_SOON)
                    } else if pending {
                        None
                    } else {
                        Some(TICK)
                    };
                    if let Some(w) = wait {
                        let _ = state.backup.wake.wait_timeout(s, w);
                    }
                }
                // Un errore imprevisto in un giro non ferma la copia per
                // sempre: si registra e si riprova al prossimo controllo.
                retry = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tick(&app))) {
                    Ok(r) => r,
                    Err(p) => {
                        let msg = p
                            .downcast_ref::<&str>()
                            .map(|s| s.to_string())
                            .or_else(|| p.downcast_ref::<String>().cloned())
                            .unwrap_or_default();
                        log::error!("copia di sicurezza: errore imprevisto nel giro: {msg}");
                        let state = app.state::<AppState>();
                        state.backup.lock().running = None;
                        // Al prossimo controllo normale, non subito: un errore
                        // che si ripete non deve girare in tondo.
                        false
                    }
                };
            }
        });
    if let Err(e) = spawned {
        log::error!("copia di sicurezza in sottofondo non avviata: {e}");
    }
}

/// La destinazione risponde entro `PROBE_TIMEOUT`? Il controllo gira in un
/// thread a parte: un volume di rete bloccato non ferma le altre.
fn probe(app: &AppHandle, d: &Destination, remote: &Arc<dyn Remote>) -> bool {
    let state = app.state::<AppState>();
    if !state.backup.lock().probing.insert(d.id.clone()) {
        // Il controllo precedente non è ancora tornato.
        return false;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let r = remote.clone();
    let id = d.id.clone();
    let app2 = app.clone();
    let spawned = std::thread::Builder::new()
        .name("copia-controllo".into())
        .spawn(move || {
            // Anche se il controllo va in errore imprevisto, la destinazione
            // non resta "in controllo" per sempre.
            // Solo "non raggiungibile" ferma il giro: un altro errore (es.
            // credenziali S3 rifiutate) lo lascia partire, così l'errore vero
            // resta visibile sulla destinazione. Un errore imprevisto del
            // controllo (panic) conta come non raggiungibile.
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match r.probe() {
                Ok(()) => true,
                Err(e) => !matches!(
                    e.downcast_ref::<photobackup::BackupError>(),
                    Some(photobackup::BackupError::Unreachable)
                ),
            }))
            .unwrap_or(false);
            app2.state::<AppState>().backup.lock().probing.remove(&id);
            let _ = tx.send(ok);
        });
    if spawned.is_err() {
        state.backup.lock().probing.remove(&d.id);
        return false;
    }
    rx.recv_timeout(PROBE_TIMEOUT).unwrap_or(false)
}

/// Un controllo di tutte le destinazioni. Vero se una richiesta è stata
/// rimandata (un altro lavoro in corso) e va ritentata presto.
fn tick(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let usable = |l: &Arc<Library>| !l.is_closed() && !state.switching.load(Ordering::SeqCst);
    let lib = match state.lib_opt() {
        Some(l) if usable(&l) => l,
        _ => {
            // Nessuna libreria utilizzabile: le richieste non valgono più.
            let mut s = state.backup.lock();
            s.soon = false;
            s.forced.clear();
            return false;
        }
    };
    {
        let mut s = state.backup.lock();
        if s.root.as_deref() != Some(lib.root.as_path()) {
            *s = Sched {
                root: Some(lib.root.clone()),
                menu_text: std::mem::take(&mut s.menu_text),
                ..Default::default()
            };
        }
    }
    // Nessuna destinazione mai aggiunta: niente da aprire né da creare.
    let st = if photobackup::state::state_path(&lib.root).exists() {
        match State::open(&lib.root) {
            Ok(s) => Some(s),
            Err(e) => {
                log::warn!("stato della copia di sicurezza non apribile: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let dests = match st.as_ref().map(|s| s.destinations()) {
        Some(Ok(d)) => d,
        Some(Err(e)) => {
            // Le richieste dell'utente restano: si riprova al prossimo
            // controllo. L'interfaccia mostra l'errore (`backup_destinations`).
            log::warn!("destinazioni della copia di sicurezza: {e:#}");
            return false;
        }
        None if photobackup::state::state_path(&lib.root).exists() => return false,
        None => Vec::new(),
    };
    let (soon, forced) = {
        let mut s = state.backup.lock();
        // Richieste per destinazioni che non ci sono più: si lasciano.
        s.forced.retain(|id, _| dests.iter().any(|d| d.id == *id));
        (std::mem::take(&mut s.soon), std::mem::take(&mut s.forced))
    };
    let mut deferred: HashMap<String, Options> = HashMap::new();
    let mut soon_deferred = false;
    let mut changed = false;
    for d in &dests {
        if !usable(&lib) {
            break;
        }
        let asked = forced.get(&d.id).copied();
        if !d.enabled && asked.is_none() {
            continue;
        }
        let (known, last_try) = {
            let s = state.backup.lock();
            (s.reachable.get(&d.id).copied(), s.last_try.get(&d.id).copied())
        };
        let due_now = asked.is_some() || soon || last_try.is_none_or(|t| t.elapsed() >= interval(d));
        // In rete si controlla solo prima di un giro (ogni controllo è una
        // richiesta al servizio); un disco anche per accorgersi che torna.
        if is_network(d) && !due_now {
            continue;
        }
        // Configurazione non valida o segreto mancante: l'errore resta
        // visibile sulla destinazione invece di sembrare "in attesa", e si
        // riprova all'intervallo successivo (non a ogni controllo: il
        // portachiavi potrebbe chiedere ogni volta il permesso).
        let failed_open = |e: anyhow::Error| {
            log::warn!("{}: {e:#}", d.name);
            state.backup.lock().last_try.insert(d.id.clone(), Instant::now());
            if let Some(st) = st.as_ref() {
                let msg = photobackup::error_code(&e);
                let rec = st
                    .run_started(&d.id)
                    .and_then(|run| st.run_ended(run, &d.id, 0, 0, 0, None, RunEnd::Failed(&msg)));
                if let Err(e) = rec {
                    log::warn!("{}: errore non registrato: {e:#}", d.name);
                }
            }
        };
        // Per il controllo basta la destinazione (una cartella non legge il
        // portachiavi); le chiavi si leggono solo prima di un giro.
        let remote = match connect::remote(d, &Keychain) {
            Ok(r) => r,
            Err(e) => {
                if due_now {
                    failed_open(e);
                    changed = true;
                }
                continue;
            }
        };
        let reachable = probe(app, d, &remote);
        let was = state.backup.lock().reachable.insert(d.id.clone(), reachable);
        changed |= was != Some(reachable);
        if !reachable {
            // L'interfaccia mostra "non raggiungibile": la richiesta
            // dell'utente non resta in sospeso all'infinito.
            continue;
        }
        let due = due_now || known == Some(false);
        if !due {
            continue;
        }
        let (remote, layout) = match connect::open(d, &Keychain) {
            Ok(r) => r,
            Err(e) => {
                failed_open(e);
                changed = true;
                continue;
            }
        };
        let Some(st) = st.as_ref() else { continue };
        match run_one(app, &lib, st, d, &layout, remote.as_ref(), asked.unwrap_or_default()) {
            Started::Yes => changed = true,
            Started::Gone => {}
            Started::Busy => {
                // Un altro lavoro (o la libreria in chiusura): si riprova.
                if let Some(o) = asked {
                    deferred.insert(d.id.clone(), o);
                }
                soon_deferred |= soon;
            }
        }
    }
    let retry = !deferred.is_empty() || soon_deferred;
    {
        let mut s = state.backup.lock();
        for (id, o) in deferred {
            let e = s.forced.entry(id).or_default();
            e.take_over |= o.take_over;
            e.restart |= o.restart;
            e.confirm_deletes |= o.confirm_deletes;
        }
        s.soon |= soon_deferred;
    }
    if changed {
        let _ = app.emit("backup-status", ());
    }
    let text = status_line(&dests);
    let update = {
        let mut s = state.backup.lock();
        let update = s.menu_text != text;
        if update {
            s.menu_text = text.clone();
        }
        update
    };
    if update {
        crate::menu::set_backup_status(app, &text);
    }
    retry
}

enum Started {
    Yes,
    /// Non partito: un altro lavoro in corso o libreria in chiusura.
    Busy,
    /// Non partito: la destinazione è stata tolta nel frattempo.
    Gone,
}

fn run_one(
    app: &AppHandle,
    lib: &Arc<Library>,
    st: &State,
    d: &Destination,
    layout: &Layout,
    remote: &dyn Remote,
    opts: Options,
) -> Started {
    let state = app.state::<AppState>();
    let Some(job) = state.jobs.start(JobKind::Backup) else {
        return Started::Busy;
    };
    // Ricontrollo dopo aver registrato il lavoro: un cambio di libreria
    // iniziato nel frattempo ha già annullato e aspettato i lavori, senza
    // vedere questo.
    if lib.is_closed() || state.switching.load(Ordering::SeqCst) {
        return Started::Busy;
    }
    {
        let mut s = state.backup.lock();
        // Rimozione in corso: `backup_remove` controlla `running` con lo
        // stesso blocco, quindi o vede questo giro e lo ferma, o il giro
        // non parte.
        if s.removing.contains(&d.id) {
            return Started::Gone;
        }
        s.last_try.insert(d.id.clone(), Instant::now());
        s.running = Some(Running {
            dest: d.id.clone(),
            progress: photobackup::Progress {
                phase: Phase::Snapshot,
                done: 0,
                total: 0,
                bytes: 0,
            },
        });
    }
    // Rimossa del tutto tra la lettura dell'elenco e qui.
    if !matches!(st.destination(&d.id), Ok(Some(_))) {
        state.backup.lock().running = None;
        return Started::Gone;
    }
    let _ = app.emit("backup-status", ());
    let cancel = job.cancel_flag();
    let mut last: Option<Instant> = None;
    let res = photobackup::run_with(lib, st, d, layout, remote, opts, &cancel, &mut |p| {
        if let Some(r) = state.backup.lock().running.as_mut() {
            r.progress = p.clone();
        }
        if last.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
            last = Some(Instant::now());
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
    let mut warning = None;
    {
        let mut s = state.backup.lock();
        s.running = None;
        s.take_over.remove(&d.id);
        match &res {
            Ok(Outcome::Complete(r)) => {
                log::info!(
                    "copia di sicurezza {}: {} originali, {} byte, {} eliminati{}",
                    d.name,
                    r.uploaded,
                    r.bytes,
                    r.deleted,
                    if r.quick { " (giro breve)" } else { "" }
                );
                if !r.damaged.is_empty() {
                    warning = Some(tr!(BackupDamaged, count = r.damaged.len()).to_string());
                }
            }
            Ok(Outcome::Cancelled(_)) => log::info!("copia di sicurezza {} interrotta", d.name),
            Ok(Outcome::NeedsTakeOver { updated_at }) => {
                s.take_over.insert(d.id.clone(), *updated_at);
            }
            Err(e) => log::warn!("copia di sicurezza {}: {e:#}", d.name),
        }
    }
    // Eventi fuori dal blocco: chi li riceve può chiedere lo stato.
    if let Some(w) = warning {
        let _ = app.emit("library-warning", w);
    }
    drop(job);
    let _ = app.emit("backup-status", ());
    Started::Yes
}

/// Riga di stato per il menu Opzioni.
fn status_line(dests: &[Destination]) -> String {
    let dests: Vec<&Destination> = dests.iter().filter(|d| d.enabled).collect();
    if dests.is_empty() {
        return tr!(BackupStatusOff).to_string();
    }
    // Una destinazione mai copiata: "mai"; altrimenti la copia più vecchia.
    if dests.iter().any(|d| d.last_ok.is_none()) {
        return tr!(BackupStatusNever).to_string();
    }
    match dests.iter().filter_map(|d| d.last_ok).min() {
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

fn views(app: &AppHandle, lib: &Library) -> anyhow::Result<Vec<DestView>> {
    let st = State::open(&lib.root)?;
    let dests = st.destinations()?;
    let state = app.state::<AppState>();
    let s = state.backup.lock();
    let now = photobackup::state::now();
    Ok(dests
        .into_iter()
        .map(|d| DestView {
            reachable: s.reachable.get(&d.id).copied(),
            running: s.running.as_ref().is_some_and(|r| r.dest == d.id),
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
            let library_id = lib.reader().library_id()?;
            let dir = photobackup::location::mirror_dir(
                std::path::Path::new(&path),
                &lib.root,
                &library_id,
            )?;
            let parent = dir.parent().map(PathBuf::from).unwrap_or_default();
            let st = State::open(&lib.root)?;
            let cfg = photobackup::location::folder_config(&dir)?;
            if !st.destinations()?.iter().any(|d| d.folder() == Some(dir.clone())) {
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
    if res.is_ok() {
        app.state::<AppState>().backup.soon();
    }
    res
}

/// Toglie la destinazione dall'elenco; la copia resta dov'è.
#[tauri::command]
pub async fn backup_remove(app: AppHandle, id: String) -> R<Vec<DestView>> {
    let state = app.state::<AppState>();
    let lib = state.lib()?;
    // Se è in corso un giro su questa destinazione, si ferma prima. Dallo
    // stesso blocco in poi nessun giro nuovo vi parte (vedi `run_one`).
    let running = {
        let mut s = state.backup.lock();
        s.removing.insert(id.clone());
        s.running.as_ref().is_some_and(|r| r.dest == id)
    };
    if running {
        state.jobs.cancel(JobKind::Backup);
    }
    let id2 = id.clone();
    let app2 = app.clone();
    let res = blocking(move || {
        if running
            && !app2
                .state::<AppState>()
                .jobs
                .wait_kind_idle(JobKind::Backup, Duration::from_secs(30))
        {
            // Il giro non si è ancora fermato: toglierla ora lascerebbe il
            // giro a scrivere su una destinazione cancellata.
            anyhow::bail!(tr!(LibraryBusy));
        }
        State::open(&lib.root)?.remove_destination(&id2)?;
        // I segreti non servono più (la copia resta dov'è).
        for kind in [SecretKind::S3, SecretKind::Keys] {
            if let Err(e) = Keychain.delete(&id2, kind) {
                log::warn!("segreto della destinazione non tolto dal portachiavi: {e:#}");
            }
        }
        views(&app2, &lib)
    })
    .await;
    app.state::<AppState>().backup.lock().removing.remove(&id);
    res
}

#[tauri::command]
pub async fn backup_set_enabled(app: AppHandle, id: String, enabled: bool) -> R<Vec<DestView>> {
    let lib = app.state::<AppState>().lib()?;
    if !enabled {
        let state = app.state::<AppState>();
        if state.backup.running_dest().as_deref() == Some(id.as_str()) {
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

/// "Copia ora": un giro subito. Con `id`, su quella destinazione e con le
/// conferme date dall'utente (subentro, copia da rifare, eliminazioni
/// sospese); senza, su
/// tutte quelle attive e senza conferme. Errore se non ce n'è nessuna.
#[tauri::command]
pub async fn backup_run_now(
    app: AppHandle,
    id: Option<String>,
    take_over: bool,
    restart: bool,
    confirm_deletes: bool,
) -> R<()> {
    let lib = app.state::<AppState>().lib()?;
    let opts = Options {
        take_over,
        restart,
        confirm_deletes,
    };
    blocking(move || {
        let state = app.state::<AppState>();
        match id {
            Some(id) => state.backup.force(&id, opts),
            None => {
                let dests: Vec<Destination> = if photobackup::state::state_path(&lib.root).exists() {
                    State::open(&lib.root)?
                        .destinations()?
                        .into_iter()
                        .filter(|d| d.enabled)
                        .collect()
                } else {
                    Vec::new()
                };
                anyhow::ensure!(!dests.is_empty(), tr!(BackupNoDestinations));
                for d in dests {
                    state.backup.force(&d.id, Options::default());
                }
            }
        }
        Ok(())
    })
    .await
}

/// Nuova destinazione in formato repository (cartella cifrata o S3), come
/// la manda l'interfaccia. I segreti arrivano qui e vanno solo nel
/// portachiavi: nessun comando li restituisce.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewRemote {
    /// `folder-encrypted` o `s3`.
    kind: String,
    /// Cartella (cartella cifrata).
    path: Option<String>,
    s3: Option<photobackup::s3::S3Config>,
    s3_secret: Option<String>,
    /// Cifrare (sempre per la cartella cifrata; su S3 si spegne solo per
    /// scelta esplicita).
    encrypt: bool,
    /// Password della copia: nuova, o per ricollegarsi a una copia cifrata
    /// esistente.
    password: Option<String>,
}

/// Nome di file accettato ovunque (Windows, GTK): il nome di una
/// destinazione S3 contiene `/`, quello di un disco Windows `E:\`.
fn portable_file_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '-' } else { c })
        .collect();
    let s = s.trim_matches(|c: char| c == '.' || c == ' ' || c == '-').to_string();
    if s.is_empty() {
        "backup".into()
    } else {
        s
    }
}

/// Chiede dove salvare la chiave di recupero e la scrive (solo dal lato
/// Rust: l'interfaccia non la vede mai). Senza, la destinazione non si crea.
fn save_recovery_key(app: &AppHandle, id: &photobackup::age::x25519::Identity, name: &str) -> anyhow::Result<()> {
    use photobackup::secrecy::ExposeSecret;
    use std::io::Write;
    use tauri_plugin_dialog::DialogExt;
    let picked = app
        .dialog()
        .file()
        .set_title(tr!(BackupRecoveryTitle).to_string())
        .set_file_name(format!("PhotoApp – {}.txt", portable_file_name(name)))
        .add_filter("txt", &["txt"])
        .blocking_save_file()
        .and_then(|p| p.as_path().map(PathBuf::from));
    let Some(path) = picked else {
        anyhow::bail!(tr!(BackupRecoveryNotSaved));
    };
    let text = connect::recovery_file(id, name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Solo l'utente può leggerla (su Windows valgono i permessi della
        // cartella scelta).
        opts.mode(0o600);
    }
    let mut f = opts.open(&path)?;
    // Il modo vale solo per un file nuovo: uno sovrascritto tiene i suoi
    // permessi, quindi si fissano anche qui.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(text.expose_secret().as_bytes())?;
    f.sync_all()?;
    drop(f);
    // Riletta: un disco pieno o una cartella cloud che rifiuta non devono
    // lasciare l'utente senza chiave senza saperlo.
    let back = std::fs::read_to_string(&path)?;
    anyhow::ensure!(back == *text.expose_secret(), tr!(BackupRecoveryNotSaved));
    Ok(())
}

/// Aggiunge una cartella cifrata o una destinazione S3. Se la destinazione
/// ha già una copia cifrata di questa libreria (computer nuovo, app
/// reinstallata) ci si ricollega con la sua password; altrimenti deve essere
/// vuota.
#[tauri::command]
pub async fn backup_add_remote(app: AppHandle, req: NewRemote) -> R<Vec<DestView>> {
    let lib = app.state::<AppState>().lib()?;
    let res = blocking({
        let app = app.clone();
        move || add_remote(&app, &lib, req)
    })
    .await;
    if res.is_ok() {
        app.state::<AppState>().backup.soon();
    }
    res
}

fn add_remote(app: &AppHandle, lib: &Arc<Library>, req: NewRemote) -> anyhow::Result<Vec<DestView>> {
    let library_id = lib.reader().library_id()?;
    let st = State::open(&lib.root)?;
    let password = req.password.filter(|p| !p.is_empty()).map(SecretString::from);
    let (kind, name, mut config, remote, cloud, s3_secret): (&str, String, serde_json::Value, Arc<dyn Remote>, bool, Option<SecretString>) =
        match req.kind.as_str() {
            connect::FOLDER_ENCRYPTED => {
                let parent = PathBuf::from(req.path.unwrap_or_default());
                let dir = photobackup::location::repository_dir(&parent, &lib.root, &library_id)?;
                let parent = dir.parent().map(PathBuf::from).unwrap_or_default();
                if st.destinations()?.iter().any(|d| d.folder() == Some(dir.clone())) {
                    return views(app, lib);
                }
                let name = parent
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| parent.display().to_string());
                let cfg = photobackup::location::folder_config(&dir)?;
                let cloud = photobackup::cloud::looks_cloud_synced(&parent);
                (connect::FOLDER_ENCRYPTED, name, cfg, Arc::new(FsRemote::new(dir)), cloud, None)
            }
            connect::S3 => {
                let cfg = req.s3.ok_or_else(|| anyhow::anyhow!(tr!(BackupS3Missing)))?;
                let secret = SecretString::from(req.s3_secret.unwrap_or_default());
                let remote = photobackup::s3::S3Remote::new(&cfg, &secret)?;
                let same = |d: &Destination| {
                    connect::s3_config(d).is_ok_and(|c| {
                        (c.endpoint.trim(), c.bucket.trim(), c.prefix.trim_matches('/'))
                            == (cfg.endpoint.trim(), cfg.bucket.trim(), cfg.prefix.trim_matches('/'))
                    })
                };
                if st.destinations()?.iter().any(same) {
                    return views(app, lib);
                }
                let prefix = cfg.prefix.trim_matches('/');
                let name = if prefix.is_empty() {
                    cfg.bucket.trim().to_string()
                } else {
                    format!("{}/{prefix}", cfg.bucket.trim())
                };
                (connect::S3, name, serde_json::json!({ "s3": cfg }), Arc::new(remote), false, Some(secret))
            }
            k => anyhow::bail!("tipo di destinazione sconosciuto: {k}"),
        };
    // La cartella cifrata lo è sempre.
    let encrypt = req.encrypt || kind == connect::FOLDER_ENCRYPTED;
    let setup = connect::prepare(remote.as_ref(), &library_id, encrypt, password.as_ref())?;
    // Cifratura chiesta: mai una destinazione senza chiave.
    if encrypt && matches!(setup, connect::Setup::New(None) | connect::Setup::Existing(None)) {
        return Err(photobackup::BackupError::NotEncrypted.into());
    }
    let (keys, new_repo) = match setup {
        connect::Setup::New(Some((keys, id, protected))) => {
            // Prima di tutto la chiave di recupero: se l'utente annulla non
            // resta niente, né qui né sulla destinazione.
            save_recovery_key(app, &id, &name)?;
            (Some(keys), Some(Some(protected)))
        }
        connect::Setup::New(None) => (None, Some(None)),
        connect::Setup::Existing(keys) => (keys, None),
    };
    anyhow::ensure!(
        kind != connect::FOLDER_ENCRYPTED || keys.is_some(),
        "cartella cifrata senza chiave"
    );
    if let Some(k) = &keys {
        config["recipient"] = serde_json::Value::String(k.recipient());
    }
    let dest = st.add_destination(kind, &name, &config, cloud)?;
    let done = (|| -> anyhow::Result<()> {
        if let Some(s) = &s3_secret {
            Keychain.set(&dest.id, SecretKind::S3, s)?;
        }
        if let Some(k) = &keys {
            Keychain.set(&dest.id, SecretKind::Keys, &k.local_secret())?;
        }
        if let Some(protected) = new_repo {
            photobackup::layout::init_repository(
                remote.as_ref(),
                &library_id,
                &dest.id,
                &st.writer()?,
                keys.as_ref().zip(protected.as_deref()),
            )?;
        }
        Ok(())
    })();
    if let Err(e) = done {
        // Niente di mezzo: la destinazione e i suoi segreti si tolgono.
        if let Err(e2) = st.remove_destination(&dest.id) {
            log::warn!("destinazione non tolta dopo un errore: {e2:#}");
        }
        for k in [SecretKind::S3, SecretKind::Keys] {
            if let Err(e2) = Keychain.delete(&dest.id, k) {
                log::warn!("segreto non tolto dal portachiavi dopo un errore: {e2:#}");
            }
        }
        return Err(e);
    }
    views(app, lib)
}

/// Il bucket S3 della destinazione è protetto dalle eliminazioni
/// (versioning od Object Lock)? `None` se non si sa (o non è S3).
#[tauri::command]
pub async fn backup_s3_protection(app: AppHandle, id: String) -> R<Option<bool>> {
    let lib = app.state::<AppState>().lib()?;
    blocking(move || {
        let Some(d) = State::open(&lib.root)?.destination(&id)? else {
            return Ok(None);
        };
        if d.kind != connect::S3 {
            return Ok(None);
        }
        let cfg = connect::s3_config(&d)?;
        let Some(secret) = Keychain.get(&d.id, SecretKind::S3)? else {
            return Ok(None);
        };
        Ok(photobackup::s3::S3Remote::new(&cfg, &secret)?.protection())
    })
    .await
}

// --- Ripristino ---

/// Da dove si ripristina: una destinazione già configurata (segreti dal
/// portachiavi) o una indicata ora (computer nuovo, libreria persa). La
/// chiave di recupero arriva come percorso del file: la legge Rust.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreFrom {
    dest: Option<String>,
    kind: Option<String>,
    path: Option<String>,
    s3: Option<photobackup::s3::S3Config>,
    s3_secret: Option<String>,
    password: Option<String>,
    recovery_file: Option<String>,
}

type Pending = (Arc<dyn Remote>, photobackup::restore::Source);

/// Copia aperta e sbloccata in attesa della cartella: solo in memoria, fino
/// al ripristino riuscito o alla chiusura della procedura.
struct PendingSlot {
    /// Cresce a ogni apertura e chiusura della procedura: un ripristino
    /// rimette la copia solo se nel frattempo non è cambiato nulla.
    generation: u64,
    open: Option<Pending>,
}

static PENDING: Mutex<PendingSlot> = Mutex::new(PendingSlot {
    generation: 0,
    open: None,
});

fn pending() -> std::sync::MutexGuard<'static, PendingSlot> {
    PENDING.lock().unwrap_or_else(|p| p.into_inner())
}

/// Destinazione da cui ripristinare e, se è una destinazione configurata,
/// la chiave pubblica fissata in locale (la copia deve dichiarare quella).
fn restore_remote(app: &AppHandle, req: &RestoreFrom) -> anyhow::Result<(Arc<dyn Remote>, Option<String>)> {
    if let Some(id) = &req.dest {
        let lib = app.state::<AppState>().lib().map_err(anyhow::Error::msg)?;
        let d = State::open(&lib.root)?
            .destination(id)?
            .ok_or_else(|| anyhow::anyhow!(tr!(BackupDestinationGone)))?;
        return Ok((connect::remote(&d, &Keychain)?, connect::recipient_of(&d)));
    }
    match req.kind.as_deref() {
        Some(connect::FOLDER_ENCRYPTED) => Ok((
            Arc::new(FsRemote::new(PathBuf::from(req.path.clone().unwrap_or_default()))),
            None,
        )),
        Some(connect::S3) => {
            let cfg = req.s3.as_ref().ok_or_else(|| anyhow::anyhow!(tr!(BackupS3Missing)))?;
            let secret = SecretString::from(req.s3_secret.clone().unwrap_or_default());
            Ok((Arc::new(photobackup::s3::S3Remote::new(cfg, &secret)?), None))
        }
        k => anyhow::bail!("tipo di destinazione sconosciuto: {k:?}"),
    }
}

/// Apre e sblocca la copia; restituisce cosa contiene. La chiave sbloccata
/// resta qui (mai verso l'interfaccia) fino al ripristino.
#[tauri::command]
pub async fn backup_restore_open(
    app: AppHandle,
    req: RestoreFrom,
) -> R<photobackup::restore::Summary> {
    use photobackup::restore::Credential;
    blocking(move || {
        let (remote, pinned) = restore_remote(&app, &req)?;
        let cred = match (req.recovery_file.filter(|p| !p.is_empty()), req.password.filter(|p| !p.is_empty())) {
            (Some(path), _) => {
                // Il file salvato alla configurazione è piccolo: un file
                // enorme non è una chiave di recupero.
                let mut text = String::new();
                std::fs::File::open(&path)
                    .and_then(|f| f.take(64 * 1024).read_to_string(&mut text))
                    .map_err(|e| anyhow::anyhow!("{}: {e}", tr!(BackupRecoveryUnreadable)))?;
                Some(Credential::RecoveryKey(SecretString::from(text)))
            }
            (None, Some(pw)) => Some(Credential::Password(SecretString::from(pw))),
            (None, None) => None,
        };
        let src = photobackup::restore::open(remote.as_ref(), cred.as_ref(), pinned.as_deref())?;
        let summary = src.summary();
        // Nuova apertura: un ripristino ancora in corso non la sostituisce.
        let mut p = pending();
        p.generation += 1;
        p.open = Some((remote, src));
        drop(p);
        Ok(summary)
    })
    .await
}

/// Esito del ripristino per l'interfaccia.
#[derive(Serialize)]
pub struct RestoreDone {
    path: String,
    report: photobackup::restore::Report,
}

/// Ripristina la copia aperta con `backup_restore_open` nella cartella
/// scelta: dentro, in `PhotoApp.photoapp` (o nella cartella stessa se è già
/// una `.photoapp`, per riprendere un ripristino interrotto).
#[tauri::command]
pub async fn backup_restore_run(app: AppHandle, folder: String) -> R<RestoreDone> {
    let Some(job) = app.state::<AppState>().jobs.start(JobKind::Restore) else {
        return Err(tr!(RestoreBusy).into());
    };
    blocking(move || {
        let _job = job;
        let (generation, taken) = {
            let mut p = pending();
            (p.generation, p.open.take())
        };
        let Some((remote, src)) = taken else {
            anyhow::bail!(tr!(RestoreNotOpen));
        };
        let picked = PathBuf::from(folder);
        let target = if picked.extension().is_some_and(|e| e == "photoapp") {
            picked
        } else {
            picked.join("PhotoApp.photoapp")
        };
        let cancel = _job.cancel_flag();
        let mut last: Option<Instant> = None;
        let res = photobackup::restore::restore(remote.as_ref(), &src, &target, &cancel, &mut |p| {
            if last.is_none_or(|t| t.elapsed() >= Duration::from_millis(250)) {
                last = Some(Instant::now());
                let _ = app.emit("restore-progress", p.clone());
            }
        });
        let finished = res.as_ref().is_ok_and(|r| !r.cancelled && r.failed.is_empty());
        // Si può riprovare o riprendere senza reinserire la password, se la
        // procedura è ancora aperta.
        if !finished {
            let mut p = pending();
            if p.generation == generation && p.open.is_none() {
                p.open = Some((remote, src));
            }
        }
        Ok(RestoreDone {
            path: target.display().to_string(),
            report: res?,
        })
    })
    .await
}

#[tauri::command]
pub fn backup_restore_cancel(app: AppHandle) {
    app.state::<AppState>().jobs.cancel(JobKind::Restore);
}

/// Procedura chiusa: la chiave sbloccata si dimentica, anche quella di un
/// ripristino che sta ancora finendo.
#[tauri::command]
pub fn backup_restore_forget() {
    let mut p = pending();
    p.generation += 1;
    p.open = None;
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
            catalog_mark: None,
            checked_at: None,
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
        assert_eq!(age_level(&dest(0, Some(now - day), 0), now), Age::Ok);
        assert_eq!(age_level(&dest(0, Some(now - 8 * day), 0), now), Age::Warn);
        assert_eq!(age_level(&dest(0, Some(now - 31 * day), 0), now), Age::Alarm);
        // Mai riuscita: avviso dopo un giorno, allarme dopo 30.
        assert_eq!(age_level(&dest(0, None, now - 3600), now), Age::Ok);
        assert_eq!(age_level(&dest(0, None, now - 2 * day), now), Age::Warn);
        assert_eq!(age_level(&dest(0, None, now - 40 * day), now), Age::Alarm);
    }

    #[test]
    fn recovery_file_names_are_portable() {
        assert_eq!(portable_file_name("bucket/PhotoApp"), "bucket-PhotoApp");
        assert_eq!(portable_file_name("E:\\"), "E");
        assert_eq!(portable_file_name("Disco: foto?"), "Disco- foto");
        assert_eq!(portable_file_name("///"), "backup");
    }

    #[test]
    fn menu_status_shows_never_or_the_oldest_copy() {
        assert_eq!(status_line(&[]), tr!(BackupStatusOff).to_string());
        let never = [dest(0, Some(10), 0), dest(0, None, 0)];
        assert_eq!(status_line(&never), tr!(BackupStatusNever).to_string());
    }
}
