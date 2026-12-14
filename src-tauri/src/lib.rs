//! Shell Tauri: espone il motore `photocore` all'interfaccia.

mod backup;
mod editors;
mod faces;
mod geocode;
mod jobs;
mod keychain;
mod media;
mod menu;
mod share;

use photocore::applephotos::{self, AppleImportReport};
use photocore::db::{Album, AssetDetail, Db, Filter, MapPoint, Stats};
use photocore::i18n::{self, Lang};
use photocore::import::{self, Progress};
use photocore::tr;
use photocore::Library;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use tauri::ipc::Response;
use tauri::{AppHandle, Emitter, Manager, State};

pub struct AppState {
    lib: RwLock<Option<Arc<Library>>>,
    cancel: Arc<AtomicBool>,
    importing: AtomicBool,
    /// Apertura di una libreria o ripristino di un backup in corso: niente
    /// import, verifiche o export finché la libreria cambia.
    switching: AtomicBool,
    /// Annullamento dell'export in corso (uno per volta; `None` = nessuno).
    export_job: std::sync::Mutex<Option<Arc<AtomicBool>>>,
    faces_running: AtomicBool,
    faces_cancel: Arc<AtomicBool>,
    faces_models: std::sync::Mutex<Option<Arc<photocore::faces::FaceModels>>>,
    rebuilding: AtomicBool,
    rebuild_cancel: Arc<AtomicBool>,
    /// Perché l'ultima libreria non si è aperta all'avvio (catalogo rovinato,
    /// libreria in uso altrove…): l'interfaccia lo mostra così com'è, con il
    /// tipo dell'errore se l'interfaccia lo tratta a parte (vedi
    /// `photocore::error::ErrorKind`).
    open_error: std::sync::Mutex<Option<(String, Option<&'static str>)>>,
    /// L'utente ha confermato l'uscita con un lavoro in corso.
    quit_confirmed: AtomicBool,
    /// Lavori in sottofondo senza flag proprio (vedi `jobs`).
    jobs: jobs::JobRegistry,
    /// Pianificazione della copia di sicurezza (vedi `backup`).
    backup: backup::Scheduler,
}

pub(crate) type R<T> = Result<T, String>;

/// Messaggio d'errore leggibile (con le cause, senza dettagli di debug).
pub(crate) fn e<E: std::fmt::Display>(err: E) -> String {
    format!("{err:#}")
}

/// Messaggio di un errore con il suo tipo davanti (`[no_space] …`, vedi
/// `photocore::error::with_code`), se ne ha uno: l'interfaccia lo riconosce
/// (es. per offrire "Importa comunque") e lo toglie prima di mostrarlo.
pub(crate) fn coded_err(err: anyhow::Error) -> String {
    match photocore::error::kind_of(&err) {
        Some(k) => photocore::error::with_code(k, &format!("{err:#}")),
        None => format!("{err:#}"),
    }
}

/// Esegue lavoro bloccante (disco, decodifica) fuori dal runtime async.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> R<T> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(e)?
        .map_err(e)
}

/// Lavoro sulla connessione di scrittura, fuori dal runtime async: la
/// connessione può essere occupata da un blocco di import per qualche secondo.
pub(crate) async fn with_db<T: Send + 'static>(
    state: &State<'_, AppState>,
    f: impl FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
) -> R<T> {
    let lib = state.lib()?;
    blocking(move || f(&lib.db())).await
}

/// Lettura dal catalogo, fuori dal runtime async.
pub(crate) async fn with_reader<T: Send + 'static>(
    state: &State<'_, AppState>,
    f: impl FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
) -> R<T> {
    let lib = state.lib()?;
    blocking(move || f(&lib.reader())).await
}

/// Griglia in forma binaria (vedi `photocore::db::grid_bytes`).
pub(crate) fn grid_response(
    items: anyhow::Result<Vec<photocore::db::GridItem>>,
) -> anyhow::Result<Response> {
    Ok(Response::new(photocore::db::grid_bytes(&items?)?))
}

/// Un flag di "operazione in corso" preso con `swap`: torna libero al drop,
/// anche se il comando finisce con un errore.
struct Held<'a>(&'a AtomicBool);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Prende `flag` (errore `busy` se è già preso).
fn hold<'a>(flag: &'a AtomicBool, busy: &str) -> R<Held<'a>> {
    if flag.swap(true, Ordering::SeqCst) {
        return Err(busy.to_string());
    }
    Ok(Held(flag))
}

/// Export in corso: libera il posto al drop.
struct ExportJob<'a>(&'a AppState);

impl Drop for ExportJob<'_> {
    fn drop(&mut self) {
        *self.0.export_job.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

impl AppState {
    fn exporting(&self) -> bool {
        self.export_job
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// Per aprire un'altra libreria o ripristinare un backup: nient'altro
    /// deve lavorare sulla libreria attuale. Prima si prende il flag, poi si
    /// controllano gli altri (che a loro volta controllano questo dopo aver
    /// preso il proprio): niente finestre tra controllo e azione.
    /// Come `begin_switch`, per chi tiene già il flag dell'import.
    fn begin_switch_during_import(&self) -> R<Held<'_>> {
        let held = hold(&self.switching, tr!(LibraryBusy))?;
        if self.rebuilding.load(Ordering::SeqCst) || self.exporting() {
            return Err(tr!(LibraryBusy).into());
        }
        Ok(held)
    }

    fn begin_switch(&self) -> R<Held<'_>> {
        let held = hold(&self.switching, tr!(LibraryBusy))?;
        if self.importing.load(Ordering::SeqCst)
            || self.rebuilding.load(Ordering::SeqCst)
            || self.exporting()
        {
            return Err(tr!(LibraryBusy).into());
        }
        Ok(held)
    }

    /// Avvia un export con il suo annullamento (uno alla volta).
    fn begin_export(&self) -> R<(ExportJob<'_>, Arc<AtomicBool>)> {
        let cancel = {
            let mut slot = self.export_job.lock().unwrap_or_else(|p| p.into_inner());
            if slot.is_some() {
                return Err(tr!(ExportRunning).into());
            }
            let c = Arc::new(AtomicBool::new(false));
            *slot = Some(c.clone());
            c
        };
        let job = ExportJob(self);
        if self.switching.load(Ordering::SeqCst) {
            return Err(tr!(LibraryBusy).into());
        }
        Ok((job, cancel))
    }

    /// Import, export, verifica o cambio di libreria in corso.
    fn job_running(&self) -> bool {
        self.importing.load(Ordering::SeqCst)
            || self.rebuilding.load(Ordering::SeqCst)
            || self.switching.load(Ordering::SeqCst)
            || self.exporting()
            || self.jobs.needs_quit_confirm()
    }

    fn lib_opt(&self) -> Option<Arc<Library>> {
        self.lib.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
    pub fn lib(&self) -> R<Arc<Library>> {
        self.lib_opt().ok_or_else(|| tr!(NoLibraryOpen).to_string())
    }
    /// La libreria non si è potuta (ri)aprire: l'errore resta per la
    /// schermata "libreria non apribile" (vedi `offline_library`) e
    /// l'interfaccia ci passa (evento "library-offline").
    fn offline_after(&self, app: &AppHandle, err: &anyhow::Error) {
        *self.open_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(open_error_of(err));
        let _ = app.emit("library-offline", ());
    }

    /// Apertura di `path` non riuscita: se è la libreria configurata e
    /// nessuna è aperta (il pulsante "Riprova"), il motivo diventa quello
    /// della schermata "libreria non apribile"; `None`: non raggiungibile.
    /// Su ogni ramo d'errore, così non resta il motivo di un tentativo
    /// precedente.
    fn note_open_failure(
        &self,
        app: &AppHandle,
        path: &std::path::Path,
        err: Option<&anyhow::Error>,
    ) {
        if records_open_error(
            self.lib_opt().is_some(),
            load_config(app).library.as_deref(),
            path,
        ) {
            *self.open_error.lock().unwrap_or_else(|p| p.into_inner()) = err.map(open_error_of);
        }
    }

    fn set_lib(&self, lib: Library) {
        // La libreria di prima non lavora più in background.
        let new_root = lib.root.clone();
        let old = self
            .lib
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .replace(Arc::new(lib));
        if let Some(old) = old {
            retire(&old, &new_root);
        }
        *self.open_error.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Toglie la libreria aperta e aspetta che nessun altro la usi più
    /// (manutenzione in background, analisi dei volti, comandi in corso),
    /// fino a `timeout`; poi la chiude (sessione chiusa nel catalogo). Prima
    /// la segna come in chiusura: la manutenzione smette di eliminare e fare
    /// backup. Bloccante. Se qualcuno la tiene ancora la si rimette al suo
    /// posto (riaperta) e si restituisce falso.
    fn close_lib(&self, app: &AppHandle, timeout: std::time::Duration) -> bool {
        let Some(old) = self.lib.write().unwrap_or_else(|p| p.into_inner()).take() else {
            return true;
        };
        old.close();
        let started = std::time::Instant::now();
        while Arc::strong_count(&old) > 1 {
            if started.elapsed() > timeout {
                let root = old.root.clone();
                // Chi la tiene ancora la chiuderà più tardi: non deve chiudere
                // la sessione di quella che si apre al suo posto.
                old.abandon();
                drop(old);
                // Un'istanza nuova sulla stessa cartella (il blocco è condiviso
                // nello stesso processo): quella vecchia resta chiusa. La
                // manutenzione (fermata con la vecchia) riparte.
                match Library::open(&root) {
                    Ok(lib) => {
                        self.set_lib(lib);
                        if let Some(l) = self.lib_opt() {
                            maintenance(app, l);
                        }
                    }
                    Err(err) => {
                        log::warn!("{}: libreria non riaperta: {err:#}", root.display());
                        self.offline_after(app, &err);
                    }
                }
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        drop(old);
        true
    }
}

/// Quanto aspettare che la manutenzione o un comando in corso lascino la
/// libreria prima di sostituirne il catalogo.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Serialize, Deserialize, Default)]
struct Config {
    library: Option<PathBuf>,
}

fn config_path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("config.json"))
}

/// Identificativo usato fino alla 0.1.1: la configurazione (ultima libreria
/// aperta) viene ripresa da lì la prima volta.
const OLD_IDENTIFIER: &str = "io.github.photoapp";

fn migrate_config(app: &AppHandle) {
    let Some(new) = config_path(app) else { return };
    if new.exists() {
        return;
    }
    let Some(base) = new.parent().and_then(|d| d.parent()) else {
        return;
    };
    let old = base.join(OLD_IDENTIFIER).join("config.json");
    if old.exists() {
        if let Some(d) = new.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::copy(&old, &new);
    }
}

fn load_config(app: &AppHandle) -> Config {
    config_path(app)
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_config(app: &AppHandle, cfg: &Config) {
    if let Some(p) = config_path(app) {
        let res = p
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&p, serde_json::to_vec_pretty(cfg).unwrap_or_default()));
        if let Err(err) = res {
            log::warn!("impossibile salvare la configurazione: {err}");
        }
    }
}

/// Messaggio e tipo di un errore d'apertura, per `open_error`.
fn open_error_of(err: &anyhow::Error) -> (String, Option<&'static str>) {
    (
        format!("{err:#}"),
        photocore::error::kind_of(err).map(|k| k.code()),
    )
}

/// La libreria chiesta dall'interfaccia è quella configurata (l'ultima
/// usata)? Solo per quella si offrono backup e ripristino da fuori.
fn is_configured(configured: Option<&std::path::Path>, requested: &str) -> bool {
    configured.is_some_and(|c| c == std::path::Path::new(requested))
}

/// Un'apertura non riuscita va ricordata per la schermata "libreria non
/// apribile" solo se nessuna libreria è aperta e si trattava di quella
/// configurata (il pulsante "Riprova"): il motivo e il ripristino restano.
fn records_open_error(
    lib_open: bool,
    configured: Option<&std::path::Path>,
    path: &std::path::Path,
) -> bool {
    !lib_open && configured.is_some_and(|c| c == path)
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[derive(Serialize)]
struct LibraryInfo {
    path: String,
    stats: Stats,
    /// Da aggiungere agli URL `media://`: cambia quando le immagini in cache
    /// nel webview non valgono più (eliminazioni, ripristino, verifica).
    cache_gen: i64,
}

impl LibraryInfo {
    fn of(lib: &Library) -> anyhow::Result<Self> {
        let db = lib.reader();
        Ok(Self {
            path: lib.root.display().to_string(),
            stats: db.stats()?,
            cache_gen: db.cache_gen()?,
        })
    }
}

#[tauri::command]
async fn library_info(state: State<'_, AppState>) -> R<Option<LibraryInfo>> {
    let Some(lib) = state.lib_opt() else {
        return Ok(None);
    };
    blocking(move || LibraryInfo::of(&lib).map(Some)).await
}

#[tauri::command]
fn default_library_path(app: AppHandle) -> String {
    app.path()
        .picture_dir()
        .or_else(|_| app.path().home_dir())
        .map(|d| d.join("PhotoApp.photoapp").display().to_string())
        .unwrap_or_default()
}

#[derive(Serialize)]
struct OfflineLibrary {
    path: String,
    /// Errore dell'apertura all'avvio; `None` se la libreria non è
    /// raggiungibile (es. disco esterno scollegato).
    error: Option<String>,
    /// Tipo dell'errore: "locked" (aperta altrove) o "too_new" (versione più
    /// nuova di PhotoApp): lì ripristinare un backup non serve e non si offre.
    kind: Option<&'static str>,
}

/// Ultima libreria usata, se non è aperta: non raggiungibile o non apribile
/// (con il motivo).
#[tauri::command]
fn offline_library(app: AppHandle, state: State<'_, AppState>) -> Option<OfflineLibrary> {
    if state.lib_opt().is_some() {
        return None;
    }
    let path = load_config(&app).library?;
    let (error, kind) = state
        .open_error
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .unzip();
    Some(OfflineLibrary {
        path: path.display().to_string(),
        error,
        kind: kind.flatten(),
    })
}

/// L'interfaccia può chiedere backup e ripristino solo per la libreria
/// configurata (quella che non si è aperta), mai per un percorso qualsiasi.
fn configured_library(app: &AppHandle, path: &str) -> R<PathBuf> {
    match load_config(app).library {
        Some(lib) if is_configured(Some(&lib), path) => Ok(lib),
        _ => Err(tr!(PathNotAllowed).into()),
    }
}

/// Backup del catalogo di una libreria che non si apre (vedi `offline_library`).
#[tauri::command]
async fn library_backups(app: AppHandle, path: String) -> R<Vec<BackupInfo>> {
    let root = configured_library(&app, &path)?;
    blocking(move || {
        Ok(Library::backups_at(&root)
            .into_iter()
            .map(|(name, size)| BackupInfo { name, size })
            .collect())
    })
    .await
}

/// Ripristina un backup del catalogo di una libreria che non si apre, poi
/// la apre. Con una libreria aperta si usa `restore_backup`.
#[tauri::command]
async fn restore_library_backup(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    name: String,
) -> R<LibraryInfo> {
    if state.lib_opt().is_some() {
        return Err(tr!(LibraryBusy).into());
    }
    let root = configured_library(&app, &path)?;
    let _import = hold(&state.importing, tr!(WaitImportRestore))?;
    let _switch = state.begin_switch_during_import()?;
    // Nel frattempo (prima di prendere i flag) un'apertura potrebbe essere
    // riuscita: mai un ripristino sotto una libreria aperta.
    if state.lib_opt().is_some() {
        return Err(tr!(LibraryBusy).into());
    }
    blocking({
        let root = root.clone();
        move || Library::restore_backup(&root, &name)
    })
    .await?;
    let opened = tauri::async_runtime::spawn_blocking({
        let root = root.clone();
        move || Library::open(&root)
    })
    .await
    .map_err(e)?;
    let lib = match opened {
        Ok(l) => l,
        Err(err) => {
            // Ripristinato ma non apribile: resta la schermata con il motivo.
            state.offline_after(&app, &err);
            return Err(e(err));
        }
    };
    state.set_lib(lib);
    let l = state.lib()?;
    maintenance(&app, l.clone());
    save_config(
        &app,
        &Config {
            library: Some(root),
        },
    );
    blocking(move || LibraryInfo::of(&l)).await
}

#[tauri::command]
fn apple_library_path() -> Option<String> {
    applephotos::default_library().map(|p| p.display().to_string())
}

/// Apre (o crea) una libreria. Può stare ovunque, anche su un disco esterno.
#[tauri::command]
async fn open_library(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    create: Option<bool>,
) -> R<LibraryInfo> {
    let mut p = PathBuf::from(path.trim());
    if !p.join("library.db").exists() {
        if !create.unwrap_or(true) {
            let msg = tr!(NotALibrary, path = p.display());
            // Cartella che non c'è (disco scollegato): non raggiungibile;
            // altrimenti il motivo è che non è una libreria.
            let err = p.exists().then(|| anyhow::anyhow!(msg.clone()));
            state.note_open_failure(&app, &p, err.as_ref());
            return Err(msg);
        }
        // Una cartella già piena (non vuota) non diventa una libreria: la si crea dentro.
        let non_empty = p.is_dir()
            && std::fs::read_dir(&p)
                .map(|mut d| d.next().is_some())
                .unwrap_or(false);
        if non_empty && p.extension().is_none_or(|e| e != "photoapp") {
            p = p.join("PhotoApp.photoapp");
        } else if p.extension().is_none() {
            p.set_extension("photoapp");
        }
    }
    // La stessa libreria già aperta: niente seconda istanza sullo stesso catalogo.
    if let Some(cur) = state.lib_opt() {
        let same = matches!((cur.root.canonicalize(), p.canonicalize()), (Ok(a), Ok(b)) if a == b);
        if same {
            return blocking(move || LibraryInfo::of(&cur)).await;
        }
    }
    let _switch = state.begin_switch()?;
    let opened = tauri::async_runtime::spawn_blocking({
        let p = p.clone();
        let app = app.clone();
        move || {
            // Prima di aprire: la libreria da aprire può essere la copia di
            // sicurezza su cui un giro sta scrivendo (aprirla la stacca e il
            // giro sostituirebbe il catalogo sotto la nuova libreria).
            // Se un lavoro non si ferma in tempo, la libreria non si apre:
            // potrebbe ancora scrivere sulla cartella da aprire.
            anyhow::ensure!(stop_background(&app), tr!(BackgroundBusy));
            Library::open(&p)
        }
    })
    .await
    .unwrap_or_else(|join| Err(anyhow::anyhow!("{}: {join}", tr!(InternalError))));
    let lib = match opened {
        Ok(l) => l,
        Err(err) => {
            // La libreria che resta aperta riprende l'analisi dei volti,
            // fermata prima di provare ad aprire l'altra.
            if let Some(cur) = state.lib_opt() {
                faces::start_scan(&app, cur);
            }
            // "Riprova" sulla libreria che non si apre: il motivo vero (e il
            // ripristino, se serve) per la schermata, non un messaggio a parte.
            state.note_open_failure(&app, &p, Some(&err));
            return Err(e(err));
        }
    };
    state.set_lib(lib);
    let l = state.lib()?;
    maintenance(&app, l.clone());
    save_config(
        &app,
        &Config {
            library: Some(p.clone()),
        },
    );
    blocking(move || LibraryInfo::of(&l)).await
}

fn parse_filter(filter: &str, album: Option<i64>) -> Filter {
    match (filter, album) {
        (_, Some(id)) => Filter::Album(id),
        ("favorites", _) => Filter::Favorites,
        ("videos", _) => Filter::Videos,
        ("raw", _) => Filter::Raw,
        ("hidden", _) => Filter::Hidden,
        ("trash", _) => Filter::Trash,
        ("screenshots", _) => Filter::Screenshots,
        _ => Filter::All,
    }
}

/// Griglia: 16 byte per elemento (vedi `photocore::db::grid_bytes`).
#[tauri::command]
async fn grid(state: State<'_, AppState>, filter: String, album: Option<i64>) -> R<Response> {
    let f = parse_filter(&filter, album);
    with_reader(&state, move |db| grid_response(db.grid(f))).await
}

#[tauri::command]
async fn search(state: State<'_, AppState>, query: String) -> R<Response> {
    with_reader(&state, move |db| grid_response(db.search(&query))).await
}

/// Dati di scatto (letti dal file la prima volta, per le foto importate
/// prima che PhotoApp li salvasse).
#[tauri::command]
async fn shot_info(state: State<'_, AppState>, id: i64) -> R<photocore::db::ShotInfo> {
    let lib = state.lib()?;
    blocking(move || {
        let a = lib.asset(id)?;
        lib.shot_info(&a)
    })
    .await
}

#[tauri::command]
async fn set_text(
    state: State<'_, AppState>,
    id: i64,
    title: Option<String>,
    caption: Option<String>,
) -> R<()> {
    with_db(&state, move |db| {
        db.set_text(id, title.as_deref(), caption.as_deref())
    })
    .await
}

#[tauri::command]
async fn set_taken_at(
    state: State<'_, AppState>,
    ids: Vec<i64>,
    at: Option<i64>,
    shift: Option<i64>,
) -> R<()> {
    with_db(&state, move |db| {
        db.set_taken_at(&ids, at, shift.unwrap_or(0))
    })
    .await
}

#[tauri::command]
async fn set_screenshot(state: State<'_, AppState>, ids: Vec<i64>, value: bool) -> R<()> {
    with_db(&state, move |db| db.set_screenshot(&ids, value)).await
}

#[derive(Serialize)]
struct BackupInfo {
    name: String,
    size: u64,
}

#[tauri::command]
async fn backups(state: State<'_, AppState>) -> R<Vec<BackupInfo>> {
    let lib = state.lib()?;
    blocking(move || {
        Ok(lib
            .backups()
            .into_iter()
            .map(|(name, size)| BackupInfo { name, size })
            .collect())
    })
    .await
}

#[tauri::command]
async fn backup_now(state: State<'_, AppState>) -> R<String> {
    let lib = state.lib()?;
    // Uno alla volta con gli altri backup (vedi `Library::backup_catalog`).
    blocking(move || {
        let p = lib.backup_catalog("manuale")?;
        Ok(p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default())
    })
    .await
}

/// Ripristina un backup del catalogo: chiude la libreria, sostituisce il
/// catalogo (conservando quello attuale tra i backup) e la riapre. Prima
/// aspetta che nessun altro usi la libreria (manutenzione, analisi dei
/// volti, comandi in corso): mai un catalogo sostituito sotto chi ci sta
/// ancora scrivendo.
#[tauri::command]
async fn restore_backup(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
) -> R<LibraryInfo> {
    let root = state.lib()?.root.clone();
    // Nessun import può partire durante il ripristino (flag preso, non solo
    // controllato), né verifiche o export.
    let _import = hold(&state.importing, tr!(WaitImportRestore))?;
    let _switch = state.begin_switch_during_import()?;
    let closed = blocking({
        let app = app.clone();
        move || {
            // Chi non si ferma in tempo lo scopre `close_lib`, che aspetta.
            let _ = stop_background(&app);
            Ok(app.state::<AppState>().close_lib(&app, CLOSE_TIMEOUT))
        }
    })
    .await?;
    if !closed {
        return Err(tr!(LibraryBusy).into());
    }
    let r = blocking({
        let root = root.clone();
        move || Library::restore_backup(&root, &name)
    })
    .await;
    // Si riapre comunque, anche se il ripristino non è riuscito. Se non si
    // apre, l'interfaccia passa alla schermata con il motivo e il ripristino.
    let opened = tauri::async_runtime::spawn_blocking(move || Library::open(&root))
        .await
        .map_err(e)?;
    let lib = match opened {
        Ok(l) => l,
        Err(err) => {
            state.offline_after(&app, &err);
            return Err(r.err().unwrap_or_else(|| e(err)));
        }
    };
    state.set_lib(lib);
    let l = state.lib()?;
    maintenance(&app, l.clone());
    r?;
    blocking(move || LibraryInfo::of(&l)).await
}

#[tauri::command]
async fn grid_ids(state: State<'_, AppState>, ids: Vec<i64>) -> R<Response> {
    with_reader(&state, move |db| grid_response(db.grid_ids(&ids))).await
}

#[tauri::command]
async fn map_points(state: State<'_, AppState>) -> R<Vec<MapPoint>> {
    let lib = state.lib()?;
    blocking(move || lib.reader().map_points()).await
}

#[tauri::command]
async fn asset(state: State<'_, AppState>, id: i64) -> R<AssetDetail> {
    let lib = state.lib()?;
    blocking(move || lib.asset(id)).await
}

#[tauri::command]
async fn albums(state: State<'_, AppState>) -> R<Vec<Album>> {
    with_reader(&state, move |db| db.albums()).await
}

#[tauri::command]
async fn create_album(
    state: State<'_, AppState>,
    name: String,
    parent: Option<i64>,
    folder: Option<bool>,
) -> R<i64> {
    with_db(&state, move |db| {
        db.create_album(&name, parent, folder.unwrap_or(false), now(), None)
    })
    .await
}

#[tauri::command]
async fn rename_album(state: State<'_, AppState>, id: i64, name: String) -> R<()> {
    with_db(&state, move |db| db.rename_album(id, &name)).await
}

#[tauri::command]
async fn delete_album(state: State<'_, AppState>, id: i64) -> R<()> {
    with_db(&state, move |db| db.delete_album(id)).await
}

#[tauri::command]
async fn move_album(state: State<'_, AppState>, id: i64, parent: Option<i64>) -> R<()> {
    with_db(&state, move |db| db.move_album(id, parent)).await
}

#[tauri::command]
async fn set_album_sort(
    state: State<'_, AppState>,
    album: i64,
    sort: photocore::db::AlbumSort,
) -> R<()> {
    with_db(&state, move |db| db.set_album_sort(album, sort)).await
}

#[tauri::command]
async fn reorder_album(
    state: State<'_, AppState>,
    album: i64,
    ids: Vec<i64>,
    before: Option<i64>,
) -> R<()> {
    with_db(&state, move |db| db.reorder_album(album, &ids, before)).await
}

#[tauri::command]
async fn set_album_cover(state: State<'_, AppState>, album: i64, asset: Option<i64>) -> R<()> {
    with_db(&state, move |db| db.set_album_cover(album, asset)).await
}

#[tauri::command]
async fn set_use_original(state: State<'_, AppState>, id: i64, value: bool) -> R<()> {
    with_db(&state, move |db| db.set_use_original(id, value)).await
}

#[tauri::command]
async fn add_to_album(state: State<'_, AppState>, album: i64, ids: Vec<i64>) -> R<()> {
    with_db(&state, move |db| db.add_to_album(album, &ids)).await
}

#[tauri::command]
async fn remove_from_album(state: State<'_, AppState>, album: i64, ids: Vec<i64>) -> R<()> {
    with_db(&state, move |db| db.remove_from_album(album, &ids)).await
}

#[tauri::command]
async fn set_favorite(state: State<'_, AppState>, ids: Vec<i64>, value: bool) -> R<()> {
    with_db(&state, move |db| db.set_favorite(&ids, value)).await
}

#[tauri::command]
async fn set_hidden(state: State<'_, AppState>, ids: Vec<i64>, value: bool) -> R<()> {
    with_db(&state, move |db| db.set_hidden(&ids, value)).await
}

#[tauri::command]
async fn trash(state: State<'_, AppState>, ids: Vec<i64>, restore: Option<bool>) -> R<()> {
    let when = if restore.unwrap_or(false) {
        None
    } else {
        Some(now())
    };
    with_db(&state, move |db| db.trash(&ids, when)).await
}

/// Elimina definitivamente (dal cestino): restituisce [elementi, byte liberati].
#[tauri::command]
async fn purge(state: State<'_, AppState>, ids: Vec<i64>) -> R<(usize, u64)> {
    let lib = state.lib()?;
    blocking(move || lib.purge(&ids)).await
}

#[tauri::command]
async fn empty_trash(state: State<'_, AppState>) -> R<(usize, u64)> {
    let lib = state.lib()?;
    blocking(move || lib.empty_trash(None)).await
}

/// Come Apple Foto: ciò che è nel cestino da più di 30 giorni se ne va.
const TRASH_DAYS: i64 = 30;

/// Ferma l'analisi dei volti e gli altri lavori in sottofondo e aspetta che
/// finiscano (cambio di libreria), al massimo circa 12 secondi. Falso se un
/// lavoro registrato è ancora in corso: il cambio di libreria non parte.
/// Bloccante: va chiamata fuori dal runtime async. Se l'analisi non si
/// ferma in tempo, sarà lei a ripartire sulla nuova libreria quando finisce
/// (vedi `faces::start_scan`).
#[must_use]
fn stop_background(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    state.faces_cancel.store(true, Ordering::SeqCst);
    // Anche gli altri lavori in sottofondo (copia di sicurezza, analisi):
    // nessuno deve continuare sulla libreria che si sta lasciando.
    state.jobs.cancel_all();
    for _ in 0..300 {
        if !state.faces_running.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let idle = state.jobs.wait_idle(std::time::Duration::from_secs(6));
    if !idle {
        log::warn!("lavori in sottofondo non ancora fermi al cambio di libreria");
    }
    idle
}

/// Manutenzione all'apertura, in background: lavori rimandati dall'apertura
/// (copie di lavoro spostate da `cache/edit`, originali eliminati rimasti sul
/// disco), backup automatico del solo catalogo (se l'ultimo ha più di 24 ore
/// e il catalogo è cambiato; si salta se un altro backup è in corso; mai
/// originali né cache), file temporanei rimasti da operazioni interrotte,
/// copie di lavoro degli editor non più usate, pulizia del cestino e della
/// cache delle anteprime, poi l'analisi dei volti. Gli altri backup del
/// catalogo: prima delle migrazioni del formato ("prima-della-vN"), prima di
/// un import (non per un catalogo vuoto né per un import piccolo dopo un
/// backup automatico recente), prima di un ripristino, e quelli manuali. La
/// verifica degli originali è nella "Verifica libreria". Ogni passo si salta
/// se la libreria nel frattempo è stata chiusa (ripristino, cambio di
/// libreria).
fn maintenance(app: &AppHandle, lib: Arc<Library>) {
    let app = app.clone();
    std::thread::spawn(move || {
        lib.after_open_maintenance();
        if lib.is_closed() {
            return;
        }
        // Prima della pulizia del cestino: se il backup automatico era dovuto
        // (o ce n'è uno delle ultime 24 ore), il catalogo di prima della
        // pulizia resta in un backup, finché la rotazione dei backup lo
        // tiene. Il backup copre solo il catalogo: gli originali eliminati
        // dalla pulizia non tornano ripristinandolo.
        match lib.auto_backup_if_due() {
            Ok(Some(p)) => log::info!("backup automatico del catalogo: {}", p.display()),
            Ok(None) => {}
            Err(err) => log::warn!("backup automatico del catalogo non riuscito: {err:#}"),
        }
        // Backup che falliscono da giorni: l'interfaccia avvisa.
        if let Some(w) = lib.auto_backup_warning() {
            let _ = app.emit("library-warning", w);
        }
        if lib.is_closed() {
            return;
        }
        let (n, bytes) = lib.sweep_temps();
        if n > 0 {
            log::info!("{n} file temporanei rimasti eliminati ({bytes} byte)");
        }
        let (n, bytes) = if lib.is_closed() {
            (0, 0)
        } else {
            lib.expire_edit_copies(photocore::library::EDIT_COPY_MAX_AGE)
        };
        if n > 0 {
            log::info!("{n} copie di lavoro non più usate eliminate ({bytes} byte)");
        }
        if let Err(err) = lib.empty_trash(Some(TRASH_DAYS * 86_400)) {
            log::warn!("pulizia del cestino non riuscita: {err:#}");
        }
        if lib.is_closed() {
            return;
        }
        lib.trim_previews(photocore::library::PREVIEW_CACHE_MAX);
        // Subito prima: una chiusura arrivata durante la pulizia non deve
        // trovarsi un'analisi dei volti appena partita.
        if lib.is_closed() {
            return;
        }
        app.state::<AppState>().backup.soon();
        faces::start_scan(&app, lib);
    });
}

#[tauri::command]
async fn set_adjustments(state: State<'_, AppState>, id: i64, json: Option<String>) -> R<()> {
    let lib = state.lib()?;
    blocking(move || lib.set_adjustments(id, json.as_deref())).await
}

/// Regolazioni automatiche ("bacchetta magica") per l'editor: non salva,
/// i valori vanno nei cursori.
#[tauri::command]
async fn auto_adjust(
    state: State<'_, AppState>,
    id: i64,
    geometry: Option<String>,
) -> R<photocore::auto::Auto> {
    let lib = state.lib()?;
    // La geometria attuale dell'editor (anche non ancora salvata): si misura
    // solo la parte della foto che resta visibile.
    let geometry = match geometry.as_deref() {
        None => None,
        Some(j) => Some(photocore::edits::Adjustments::parse(j).ok_or_else(|| tr!(AdjustmentsUnreadable).to_string())?),
    };
    blocking(move || lib.auto_adjust(id, geometry.as_ref())).await
}

/// Miglioramento automatico di più elementi, salvato per ognuno; avanzamento
/// come evento "auto-progress" ([fatti, totale]).
#[tauri::command]
async fn auto_adjust_many(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Vec<i64>,
) -> R<photocore::library::AutoReport> {
    let lib = state.lib()?;
    let Some(job) = state.jobs.start(jobs::JobKind::Enhance) else {
        return Err(tr!(EnhanceBusy).into());
    };
    blocking(move || {
        let cancel = job.cancel_flag();
        let mut last: Option<std::time::Instant> = None;
        lib.auto_adjust_many(&ids, &cancel, &mut |done, total| {
            if done == total || last.is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(200)) {
                last = Some(std::time::Instant::now());
                let _ = app.emit("auto-progress", (done, total));
            }
        })
    })
    .await
}

#[tauri::command]
fn cancel_auto_adjust(state: State<'_, AppState>) {
    state.jobs.cancel(jobs::JobKind::Enhance);
}

#[tauri::command]
async fn set_location(
    state: State<'_, AppState>,
    ids: Vec<i64>,
    lat: Option<f64>,
    lon: Option<f64>,
) -> R<()> {
    with_db(&state, move |db| db.set_location(&ids, lat, lon)).await
}

/// Esegue un import (cartella, Apple Foto, recupero degli orfani): uno alla
/// volta, mai durante un cambio di libreria; l'avanzamento arriva come
/// evento "import-progress"; alla fine riparte l'analisi dei volti.
async fn run_import<T: Send + 'static>(
    app: AppHandle,
    state: State<'_, AppState>,
    job: impl FnOnce(&Library, &AtomicBool, &mut dyn FnMut(&Progress)) -> anyhow::Result<T>
        + Send
        + 'static,
) -> R<T> {
    let lib = state.lib()?;
    let _import = hold(&state.importing, tr!(ImportRunning))?;
    if state.switching.load(Ordering::SeqCst) {
        return Err(tr!(LibraryBusy).into());
    }
    state.cancel.store(false, Ordering::SeqCst);
    let cancel = state.cancel.clone();
    let emitter = app.clone();
    // Errori con il loro tipo (es. spazio insufficiente: l'interfaccia
    // offre "Importa comunque").
    let res = tauri::async_runtime::spawn_blocking({
        let lib = lib.clone();
        move || {
            job(&lib, &cancel, &mut |p: &Progress| {
                let _ = emitter.emit("import-progress", p);
            })
        }
    })
    .await
    .map_err(e)
    .and_then(|r| r.map_err(coded_err));
    // Le foto nuove vanno subito nella copia di sicurezza.
    state.backup.soon();
    faces::start_scan(&app, lib);
    res
}

/// `force`: importa anche se la stima dello spazio libero dice che non
/// basta (l'utente ha confermato "Importa comunque").
#[tauri::command]
async fn import_folder(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    force: Option<bool>,
) -> R<Progress> {
    let opts = import::ImportOptions {
        skip_space_check: force.unwrap_or(false),
    };
    run_import(app, state, move |lib, cancel, on| {
        import::import_folder_with(lib, &PathBuf::from(path), opts, cancel, on)
    })
    .await
}

#[tauri::command]
async fn import_apple(
    app: AppHandle,
    state: State<'_, AppState>,
    path: Option<String>,
    force: Option<bool>,
) -> R<AppleImportReport> {
    let src = path
        .map(PathBuf::from)
        .or_else(applephotos::default_library)
        .ok_or(tr!(AppleLibraryNotFound))?;
    let opts = import::ImportOptions {
        skip_space_check: force.unwrap_or(false),
    };
    run_import(app, state, move |lib, cancel, on| {
        applephotos::import_apple_photos_with(lib, &src, opts, cancel, on)
    })
    .await
}

/// Avvisi da mostrare per la libreria aperta: file system senza blocchi,
/// backup automatici che falliscono da giorni.
#[tauri::command]
async fn library_warnings(state: State<'_, AppState>) -> R<Vec<String>> {
    let Some(lib) = state.lib_opt() else {
        return Ok(Vec::new());
    };
    blocking(move || {
        Ok(lib
            .lock_warning()
            .into_iter()
            .chain(lib.auto_backup_warning())
            .collect())
    })
    .await
}

/// Originali su disco che il catalogo non conosce: [quanti, byte].
#[tauri::command]
async fn orphans(state: State<'_, AppState>) -> R<(usize, u64)> {
    let lib = state.lib()?;
    blocking(move || {
        let o = lib.orphans()?;
        Ok((o.len(), o.iter().map(|x| x.1).sum()))
    })
    .await
}

/// Riporta gli orfani nella libreria (come un import, con avanzamento).
#[tauri::command]
async fn recover_orphans(app: AppHandle, state: State<'_, AppState>) -> R<Progress> {
    run_import(app, state, |lib, cancel, on| {
        lib.recover_orphans(cancel, on)
    })
    .await
}

#[tauri::command]
async fn delete_orphans(state: State<'_, AppState>) -> R<(usize, u64)> {
    let lib = state.lib()?;
    // Nessun import parte mentre si eliminano gli orfani.
    let _import = hold(&state.importing, tr!(WaitImport))?;
    blocking(move || lib.delete_orphans()).await
}

/// Mostra un file nel Finder / Esplora risorse / gestore file. Solo file
/// dentro la libreria aperta (es. registri degli import).
#[tauri::command]
async fn reveal(state: State<'_, AppState>, path: String) -> R<()> {
    let lib = state.lib()?;
    let p = PathBuf::from(&path);
    let root = lib.root.canonicalize().map_err(e)?;
    let canon = p.canonicalize().map_err(e)?;
    if !canon.starts_with(&root) {
        return Err(tr!(PathNotAllowed).into());
    }
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open")
        .arg("-R")
        .arg(&canon)
        .spawn();
    // `raw_arg`: Esplora risorse vuole `/select,"percorso"` così com'è; con
    // `arg` le virgolette di Rust attorno a tutto l'argomento (percorsi con
    // spazi) non le capisce.
    #[cfg(target_os = "windows")]
    let r = {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer")
            .raw_arg(explorer_select_arg(&canon))
            .spawn()
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open")
        .arg(canon.parent().unwrap_or(&canon))
        .spawn();
    r.map(|_| ()).map_err(e)
}

/// Percorso per Esplora risorse: `canonicalize` su Windows restituisce
/// percorsi estesi (`\\?\C:\…`, `\\?\UNC\server\…`) che `explorer /select,`
/// non capisce (apre la cartella Documenti).
#[cfg_attr(not(windows), allow(dead_code))]
fn explorer_path(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    }
}

/// Argomento `/select,"percorso"` per Esplora risorse (le virgolette non
/// possono stare in un nome di file su Windows).
#[cfg_attr(not(windows), allow(dead_code))]
fn explorer_select_arg(p: &std::path::Path) -> String {
    format!("/select,\"{}\"", explorer_path(p))
}

/// Apre un indirizzo web nel browser di sistema (mai dentro l'app). Solo
/// http e https: niente file locali né altri protocolli.
#[tauri::command]
fn open_external(url: String) -> R<()> {
    if !is_web_url(&url) {
        return Err(tr!(AddressNotAllowed).into());
    }
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(&url).spawn();
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", &url])
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(&url).spawn();
    r.map(|_| ()).map_err(e)
}

/// Indirizzo http(s) senza spazi né caratteri di controllo (non può
/// diventare un'opzione o un altro comando).
fn is_web_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        && url.len() > "https://".len()
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '"')
}

/// L'utente ha confermato l'uscita con un lavoro in corso.
#[tauri::command]
fn quit_app(app: AppHandle, state: State<'_, AppState>) {
    state.quit_confirmed.store(true, Ordering::SeqCst);
    app.exit(0);
}

/// Richiesta di uscita (voce di menu "Esci" o Cmd+Q): con un lavoro in
/// corso si chiede prima conferma all'interfaccia, altrimenti si esce.
fn request_quit(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.job_running() && !state.quit_confirmed.load(Ordering::SeqCst) {
        let _ = app.emit("quit-requested", ());
    } else {
        app.exit(0);
    }
}

#[derive(Serialize)]
struct UpdateInfo {
    version: String,
    notes: Option<String>,
}

/// Tempo massimo del controllo degli aggiornamenti.
const UPDATE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Tempo massimo per stabilire la connessione del download.
const UPDATE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Download fermo (nessun byte ricevuto) da più di così: si rinuncia.
const UPDATE_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Tempo massimo del download intero: largo, un file grande su una linea
/// lenta non va interrotto.
const UPDATE_DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2 * 3600);

/// Controlla se su GitHub c'è una versione più recente (firmata).
#[tauri::command]
async fn check_update(app: AppHandle) -> R<Option<UpdateInfo>> {
    use tauri_plugin_updater::UpdaterExt;
    let up = app
        .updater_builder()
        .timeout(UPDATE_CHECK_TIMEOUT)
        .build()
        .map_err(e)?
        .check()
        .await
        .map_err(e)?;
    Ok(up.map(|u| UpdateInfo {
        version: u.version,
        notes: u.body,
    }))
}

/// Scarica e installa l'aggiornamento `version` (quello approvato
/// dall'utente: se nel frattempo ne è uscito un altro si rifiuta), poi
/// riavvia l'app. Controllo e download (con un tempo massimo di connessione
/// e uno largo per tutto il file) non bloccano nulla; dopo si prende il flag
/// del cambio di libreria (nessun import, export o verifica può partire) e
/// si ricontrollano i lavori in corso. Prima di installare la libreria si
/// toglie dallo stato e si chiude, con la sessione, aspettando chi la usa
/// ancora (su Windows l'installatore può terminare il processo); se
/// l'installazione non riesce si riapre.
#[tauri::command]
async fn install_update(app: AppHandle, state: State<'_, AppState>, version: String) -> R<()> {
    use tauri_plugin_updater::UpdaterExt;
    // Il riavvio interromperebbe un import o un export a metà.
    if state.job_running() {
        return Err(tr!(UpdateBusy).into());
    }
    let Some(mut up) = app
        .updater_builder()
        .timeout(UPDATE_CHECK_TIMEOUT)
        .configure_client(|b| {
            b.connect_timeout(UPDATE_CONNECT_TIMEOUT)
                .read_timeout(UPDATE_STALL_TIMEOUT)
        })
        .build()
        .map_err(e)?
        .check()
        .await
        .map_err(e)?
    else {
        return Err(tr!(NoUpdate).into());
    };
    // Solo la versione che l'utente ha visto e approvato.
    if up.version != version {
        return Err(tr!(UpdateChanged, version = up.version));
    }
    // Il download: tempo massimo largo (connessione e blocchi fermi hanno
    // i loro, vedi `configure_client`).
    up.timeout = Some(UPDATE_DOWNLOAD_TIMEOUT);
    let a = app.clone();
    let mut got = 0u64;
    let bytes = up
        .download(
            move |chunk, total| {
                got += chunk as u64;
                let _ = a.emit("update-progress", (got, total));
            },
            || {},
        )
        .await
        .map_err(e)?;
    let _switch = hold(&state.switching, tr!(UpdateBusy))?;
    if state.importing.load(Ordering::SeqCst)
        || state.rebuilding.load(Ordering::SeqCst)
        || state.exporting()
    {
        return Err(tr!(UpdateBusy).into());
    }
    // Il riavvio (o l'installatore) può terminare il processo senza `Drop`:
    // analisi dei volti fermata, libreria tolta dallo stato e chiusa con la
    // sessione dopo che tutti l'hanno lasciata.
    state.faces_cancel.store(true, Ordering::SeqCst);
    state.jobs.cancel_all();
    let root = state.lib_opt().map(|l| l.root.clone());
    let a = app.clone();
    let closed = tauri::async_runtime::spawn_blocking(move || {
        a.state::<AppState>().close_lib(&a, CLOSE_TIMEOUT)
    })
    .await
    .map_err(e)?;
    if !closed {
        // Qualcuno la usa ancora: `close_lib` l'ha già riaperta al suo posto.
        return Err(tr!(UpdateBusy).into());
    }
    if let Err(err) = up.install(bytes) {
        // Niente aggiornamento: la libreria torna aperta come prima, con la
        // sua manutenzione.
        if let Some(root) = root {
            let reopened = tauri::async_runtime::spawn_blocking(move || Library::open(&root))
                .await
                .map_err(e)?;
            match reopened {
                Ok(lib) => {
                    state.set_lib(lib);
                    if let Some(l) = state.lib_opt() {
                        maintenance(&app, l);
                    }
                }
                Err(open_err) => state.offline_after(&app, &open_err),
            }
        }
        return Err(e(err));
    }
    app.restart();
}

#[tauri::command]
fn cancel_import(state: State<'_, AppState>) {
    state.cancel.store(true, Ordering::SeqCst);
}

/// Esegue un export (uno alla volta, ognuno con il suo annullamento);
/// l'avanzamento arriva come evento "export-progress".
async fn run_export(
    app: AppHandle,
    state: State<'_, AppState>,
    job: impl FnOnce(
            &Library,
            &AtomicBool,
            photocore::export::OnExportProgress,
        ) -> anyhow::Result<photocore::export::ExportProgress>
        + Send
        + 'static,
) -> R<photocore::export::ExportProgress> {
    let lib = state.lib()?;
    let (_job, cancel) = state.begin_export()?;
    blocking(move || {
        job(&lib, &cancel, &mut |p| {
            let _ = app.emit("export-progress", p);
        })
    })
    .await
}

/// Export degli elementi scelti, con opzioni.
#[tauri::command]
async fn export(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Vec<i64>,
    dest: String,
    options: photocore::export::ExportOptions,
) -> R<photocore::export::ExportProgress> {
    run_export(app, state, move |lib, cancel, on| {
        photocore::export::export(lib, &ids, &PathBuf::from(dest), &options, cancel, on)
    })
    .await
}

/// Esporta tutta la libreria (tranne il cestino, nascosti compresi):
/// originali identici in cartelle anno/mese, con XMP, data dei file, video
/// delle Live Photo e (con `edited`, predefinito) le versioni modificate.
#[tauri::command]
async fn export_library(
    app: AppHandle,
    state: State<'_, AppState>,
    dest: String,
    edited: Option<bool>,
) -> R<photocore::export::ExportProgress> {
    let edited = edited.unwrap_or(true);
    run_export(app, state, move |lib, cancel, on| {
        photocore::export::export_library(lib, &PathBuf::from(dest), edited, cancel, on)
    })
    .await
}

#[tauri::command]
fn cancel_export(state: State<'_, AppState>) {
    if let Some(c) = state
        .export_job
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        c.store(true, Ordering::SeqCst);
    }
}

#[derive(Serialize)]
struct RebuildReport {
    /// Originali controllati.
    checked: usize,
    /// Nomi dei file degli originali rovinati (al massimo `REPORT_NAMES`).
    bad: Vec<String>,
    /// Quanti sono in tutto.
    bad_count: usize,
    /// Nomi dei file degli originali che non si sono potuti leggere (al
    /// massimo `REPORT_NAMES`).
    unreadable: Vec<String>,
    /// Quanti sono in tutto.
    unreadable_count: usize,
    /// Registro completo della verifica (`None` se non si è potuto scrivere).
    log_file: Option<String>,
    /// Il catalogo non si è potuto aggiornare con l'esito (messaggio).
    mark_error: Option<String>,
    /// Il registro della verifica non si è potuto scrivere (messaggio).
    log_error: Option<String>,
    cancelled: bool,
}

/// Nomi mandati all'interfaccia per tipo: l'elenco completo è nel registro.
const REPORT_NAMES: usize = 500;

#[derive(Serialize, Clone)]
struct RebuildProgress {
    /// "verify" | "caches"
    phase: &'static str,
    done: usize,
    total: usize,
}

/// Verifica completa: rilegge tutti gli originali e, con `regenerate`,
/// rigenera tutte le cache (miniature, anteprime, copie di lavoro) senza
/// svuotarle prima. Avanzamento con l'evento "rebuild-progress"; si ferma
/// con `cancel_rebuild`. Il registro completo va in `logs/`.
#[tauri::command]
async fn rebuild_library(
    app: AppHandle,
    state: State<'_, AppState>,
    regenerate: Option<bool>,
) -> R<RebuildReport> {
    let regenerate = regenerate.unwrap_or(false);
    let lib = state.lib()?;
    let _rebuild = hold(&state.rebuilding, tr!(RebuildRunning))?;
    if state.switching.load(Ordering::SeqCst) {
        return Err(tr!(LibraryBusy).into());
    }
    let cancel = state.rebuild_cancel.clone();
    cancel.store(false, Ordering::SeqCst);
    blocking(move || {
        let last =
            std::sync::Mutex::new(std::time::Instant::now() - std::time::Duration::from_secs(1));
        let emit = |phase: photocore::library::RebuildPhase, done: usize, total: usize| {
            // Al massimo un evento ogni 100 ms (più l'ultimo di ogni fase).
            let mut l = last.lock().unwrap_or_else(|p| p.into_inner());
            if done < total && done > 0 && l.elapsed().as_millis() < 100 {
                return;
            }
            *l = std::time::Instant::now();
            let phase = match phase {
                photocore::library::RebuildPhase::Verify => "verify",
                photocore::library::RebuildPhase::Caches => "caches",
            };
            let _ = app.emit("rebuild-progress", RebuildProgress { phase, done, total });
        };
        // La verifica ha già scritto il registro.
        let rep = lib.rebuild(&cancel, regenerate, &emit)?;
        // Nomi dei file, non codici: è quello che l'utente può riconoscere.
        // Se il catalogo non dà il nome, l'inizio dell'hash: il resoconto
        // non si perde per questo.
        let db = lib.reader();
        let name = |h: &str| {
            db.name_for_hash(h)
                .unwrap_or_else(|_| h.chars().take(12).collect())
        };
        let bad = rep
            .corrupt
            .iter()
            .take(REPORT_NAMES)
            .map(|h| name(h))
            .collect();
        let unreadable = rep
            .unreadable
            .iter()
            .take(REPORT_NAMES)
            .map(|(h, _)| name(h))
            .collect();
        Ok(RebuildReport {
            checked: rep.checked,
            bad,
            bad_count: rep.corrupt.len(),
            unreadable,
            unreadable_count: rep.unreadable.len(),
            log_file: rep.log_file.map(|p| p.display().to_string()),
            mark_error: rep.mark_error,
            log_error: rep.log_error,
            cancelled: rep.cancelled,
        })
    })
    .await
}

#[tauri::command]
fn cancel_rebuild(state: State<'_, AppState>) {
    state.rebuild_cancel.store(true, Ordering::SeqCst);
}

#[tauri::command]
fn external_editors() -> Vec<editors::Editor> {
    editors::detect()
}

#[tauri::command]
async fn open_in_editor(state: State<'_, AppState>, id: i64, editor: String) -> R<()> {
    let lib = state.lib()?;
    blocking(move || editors::open(&lib, id, &editor)).await
}

/// Lingua dell'interfaccia, dalle preferenze del sistema: la prima lingua
/// preferita che PhotoApp supporta (come fa macOS per le parti dell'app
/// fornite dal sistema), altrimenti l'inglese. Su macOS vale anche la lingua
/// scelta per la singola app nelle Impostazioni di Sistema.
fn detect_lang() -> Lang {
    Lang::pick(sys_locale::get_locales())
}

/// Codice della lingua dell'interfaccia: "en", "it", "fr", "de", "es", "pt", "uk" o "ru".
#[tauri::command]
fn app_lang() -> &'static str {
    i18n::lang().code()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    photocore::logging::init();
    i18n::set_lang(detect_lang());
    // TLS per i download (aggiornamenti e modelli dei volti): lo stesso
    // fornitore che usa il plugin degli aggiornamenti.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let builder = tauri::Builder::default();
    // Barra dei menu nativa con le voci nella lingua dell'interfaccia (quella
    // predefinita di Tauri è solo in inglese). Le voci dell'app arrivano
    // all'interfaccia come "menu-action" con il loro id.
    let builder = builder.menu(menu::build).on_menu_event(|app, event| {
        let id = event.id().as_ref();
        if id == menu::QUIT {
            request_quit(app);
        } else if let Some(action) = menu::ACTIONS.iter().find(|a| **a == id) {
            let _ = app.emit("menu-action", *action);
        }
    });
    builder
        // Una sola istanza: due finestre sulla stessa libreria si darebbero
        // fastidio. Riaprendo l'app si porta in primo piano quella già aperta.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            lib: RwLock::new(None),
            cancel: Arc::new(AtomicBool::new(false)),
            importing: AtomicBool::new(false),
            switching: AtomicBool::new(false),
            export_job: std::sync::Mutex::new(None),
            faces_running: AtomicBool::new(false),
            faces_cancel: Arc::new(AtomicBool::new(false)),
            faces_models: std::sync::Mutex::new(None),
            rebuilding: AtomicBool::new(false),
            rebuild_cancel: Arc::new(AtomicBool::new(false)),
            open_error: std::sync::Mutex::new(None),
            quit_confirmed: AtomicBool::new(false),
            jobs: jobs::JobRegistry::default(),
            backup: backup::Scheduler::default(),
        })
        .register_asynchronous_uri_scheme_protocol("media", |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            // Le richieste più recenti per prime (vedi media::submit).
            media::submit(move || responder.respond(media::handle(&app, &req)));
        })
        .setup(|app| {
            // Registro anche su file (ruota da solo), per capire i problemi
            // di chi non avvia l'app da un terminale.
            if let Ok(dir) = app.path().app_log_dir() {
                if let Err(err) = photocore::logging::log_to_dir(&dir) {
                    log::warn!("registro su file non disponibile: {err}");
                }
            }
            migrate_config(app.handle());
            backup::start(app.handle());
            // Riapre l'ultima libreria usata, se raggiungibile (es. disco esterno collegato).
            if let Some(path) = load_config(app.handle()).library {
                if path.join("library.db").exists() {
                    let state = app.state::<AppState>();
                    match Library::open(&path) {
                        Ok(lib) => {
                            state.set_lib(lib);
                            if let Ok(l) = state.lib() {
                                maintenance(app.handle(), l);
                            }
                        }
                        // Il motivo vero (catalogo rovinato, in uso altrove…),
                        // non un generico "non raggiungibile".
                        Err(err) => {
                            log::warn!("{}: libreria non aperta: {err:#}", path.display());
                            *state.open_error.lock().unwrap_or_else(|p| p.into_inner()) =
                                Some(open_error_of(&err));
                        }
                    }
                }
            }
            Ok(())
        })
        // Uscita (finestra chiusa o Esci) durante un import, un export o una
        // verifica: prima si chiede conferma all'interfaccia.
        .on_window_event(|w, ev| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = ev {
                let state = w.state::<AppState>();
                if state.job_running() && !state.quit_confirmed.load(Ordering::SeqCst) {
                    api.prevent_close();
                    let _ = w.emit("quit-requested", ());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            app_lang,
            library_info,
            default_library_path,
            offline_library,
            apple_library_path,
            search,
            shot_info,
            set_text,
            set_taken_at,
            set_screenshot,
            backups,
            backup_now,
            restore_backup,
            orphans,
            recover_orphans,
            delete_orphans,
            move_album,
            set_album_sort,
            reorder_album,
            set_album_cover,
            set_use_original,
            reveal,
            check_update,
            install_update,
            open_library,
            grid,
            grid_ids,
            map_points,
            asset,
            albums,
            create_album,
            rename_album,
            delete_album,
            add_to_album,
            remove_from_album,
            set_favorite,
            set_hidden,
            trash,
            purge,
            empty_trash,
            set_adjustments,
            auto_adjust,
            auto_adjust_many,
            cancel_auto_adjust,
            set_location,
            import_folder,
            import_apple,
            cancel_import,
            export,
            cancel_export,
            rebuild_library,
            cancel_rebuild,
            export_library,
            library_backups,
            restore_library_backup,
            open_external,
            quit_app,
            library_warnings,
            external_editors,
            open_in_editor,
            faces::remove_from_person,
            faces::faces_status,
            faces::faces_enable,
            faces::persons,
            faces::person_grid,
            faces::name_person,
            faces::merge_persons,
            faces::hide_person,
            faces::asset_faces,
            faces::set_face_person,
            backup::backup_destinations,
            backup::backup_add_folder,
            backup::backup_add_remote,
            backup::backup_s3_protection,
            backup::backup_restore_open,
            backup::backup_restore_run,
            backup::backup_restore_cancel,
            backup::backup_restore_forget,
            backup::backup_remove,
            backup::backup_set_enabled,
            backup::backup_set_cloud,
            backup::backup_run_now,
            backup::backup_cancel,
            share::share_asset,
            geocode::geocode
        ])
        .build(tauri::generate_context!())
        .expect("errore all'avvio di PhotoApp")
        .run(|app, ev| match ev {
            // Ultima finestra chiusa con un lavoro in corso: come sopra.
            tauri::RunEvent::ExitRequested {
                api, code: None, ..
            } => {
                let state = app.state::<AppState>();
                if state.job_running() && !state.quit_confirmed.load(Ordering::SeqCst) {
                    api.prevent_exit();
                    let _ = app.emit("quit-requested", ());
                }
            }
            // All'uscita il processo può terminare senza `Drop` della
            // libreria: la sessione si chiude qui (altrimenti alla prossima
            // apertura risulterebbe interrotta, con un backup in più).
            tauri::RunEvent::Exit => {
                let state = app.state::<AppState>();
                // Prima si ferma l'analisi dei volti: non deve scrivere dopo
                // la chiusura della sessione.
                state.faces_cancel.store(true, Ordering::SeqCst);
                state.jobs.cancel_all();
                if let Some(l) = state.lib_opt() {
                    l.close();
                    l.close_session();
                }
            }
            _ => {}
        });
}

/// Chiude l'istanza sostituita da una nuova aperta su `new_root`. Se è la
/// stessa cartella (riapertura dal benvenuto, "Riprova" dopo un disco
/// scollegato, riapertura dopo un aggiornamento) la si lascia andare: chi
/// la tiene ancora non deve chiudere, alla fine, la sessione del catalogo
/// che ora è di quella nuova.
fn retire(old: &Library, new_root: &std::path::Path) {
    if same_folder(&old.root, new_root) {
        old.abandon();
    } else {
        old.close();
    }
}

/// Stessa cartella, anche scritta in modo diverso (collegamenti, `..`).
fn same_folder(a: &std::path::Path, b: &std::path::Path) -> bool {
    a == b
        || matches!(
            (a.canonicalize(), b.canonicalize()),
            (Ok(x), Ok(y)) if x == y
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Una libreria sostituita da una nuova istanza sulla stessa cartella,
    /// chiusa più tardi da chi la teneva ancora, non chiude la sessione
    /// della nuova.
    #[test]
    fn replaced_instance_on_the_same_root_leaves_the_session_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        let old = Library::open(&root).unwrap();
        let new = Library::open(root.join("..").join("L.photoapp")).unwrap();
        retire(&old, &new.root);
        assert!(old.is_closed());
        drop(old);
        assert_eq!(
            new.reader().meta_get("session_open").unwrap().as_deref(),
            Some("1"),
            "la sessione resta aperta"
        );
        // Un'altra cartella: la vecchia si chiude soltanto (e alla fine
        // chiude la sua sessione).
        let other_root = dir.path().join("M.photoapp");
        let other = Library::open(&other_root).unwrap();
        retire(&other, &new.root);
        assert!(other.is_closed());
        drop(other);
        let db = Db::open_reader(&other_root.join("library.db")).unwrap();
        assert_eq!(
            db.meta_get("session_open").unwrap().as_deref(),
            Some("0"),
            "sessione chiusa bene"
        );
    }

    #[test]
    fn explorer_gets_plain_paths() {
        assert_eq!(
            explorer_path(std::path::Path::new(r"\\?\C:\Foto\L.photoapp\logs\a.txt")),
            r"C:\Foto\L.photoapp\logs\a.txt"
        );
        assert_eq!(
            explorer_path(std::path::Path::new(r"\\?\UNC\nas\foto\a.txt")),
            r"\\nas\foto\a.txt"
        );
        assert_eq!(
            explorer_path(std::path::Path::new("/Users/a/b.txt")),
            "/Users/a/b.txt"
        );
    }

    #[test]
    fn explorer_selects_paths_with_spaces() {
        assert_eq!(
            explorer_select_arg(std::path::Path::new(
                r"\\?\C:\Le mie foto\L.photoapp\logs\a b.txt"
            )),
            r#"/select,"C:\Le mie foto\L.photoapp\logs\a b.txt""#
        );
    }

    #[test]
    fn restore_and_open_errors_only_for_the_configured_library() {
        let cfg = std::path::Path::new("/Foto/L.photoapp");
        assert!(is_configured(Some(cfg), "/Foto/L.photoapp"));
        assert!(!is_configured(Some(cfg), "/Foto/Altra.photoapp"));
        assert!(!is_configured(None, "/Foto/L.photoapp"));
        // "Riprova" sulla libreria che non si apre: il motivo resta.
        assert!(records_open_error(false, Some(cfg), cfg));
        // Una libreria aperta, o un'altra cartella: nessun ricordo.
        assert!(!records_open_error(true, Some(cfg), cfg));
        assert!(!records_open_error(
            false,
            Some(cfg),
            std::path::Path::new("/Altrove")
        ));
        assert!(!records_open_error(false, None, cfg));
        let (msg, kind) = open_error_of(&photocore::error::coded(
            photocore::error::ErrorKind::Locked,
            "in uso",
        ));
        assert_eq!((msg.as_str(), kind), ("in uso", Some("locked")));
    }

    #[test]
    fn only_web_addresses_open_outside() {
        assert!(is_web_url("https://github.com/x/y/releases"));
        assert!(is_web_url("http://example.com"));
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://a b",
            "https://",
            "-a https://x",
            "smb://nas",
            "https://x\"y",
        ] {
            assert!(!is_web_url(bad), "{bad}");
        }
    }
}
