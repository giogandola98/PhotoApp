//! Shell Tauri: espone il motore `photocore` all'interfaccia.

mod editors;
mod faces;
mod media;
#[cfg(target_os = "macos")]
mod menu;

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
}

pub(crate) type R<T> = Result<T, String>;

/// Messaggio d'errore leggibile (con le cause, senza dettagli di debug).
pub(crate) fn e<E: std::fmt::Display>(err: E) -> String {
    format!("{err:#}")
}

/// Esegue lavoro bloccante (disco, decodifica) fuori dal runtime async.
pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> R<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(e)?.map_err(e)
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
pub(crate) fn grid_response(items: anyhow::Result<Vec<photocore::db::GridItem>>) -> anyhow::Result<Response> {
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
        self.export_job.lock().unwrap_or_else(|p| p.into_inner()).is_some()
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
        if self.importing.load(Ordering::SeqCst) || self.rebuilding.load(Ordering::SeqCst) || self.exporting() {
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

    fn lib_opt(&self) -> Option<Arc<Library>> {
        self.lib.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
    pub fn lib(&self) -> R<Arc<Library>> {
        self.lib_opt().ok_or_else(|| tr!(NoLibraryOpen).to_string())
    }
    fn set_lib(&self, lib: Library) {
        *self.lib.write().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(lib));
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Config {
    library: Option<PathBuf>,
}

fn config_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join("config.json"))
}

/// Identificativo usato fino alla 0.1.1: la configurazione (ultima libreria
/// aperta) viene ripresa da lì la prima volta.
const OLD_IDENTIFIER: &str = "io.github.photoapp";

fn migrate_config(app: &AppHandle) {
    let Some(new) = config_path(app) else { return };
    if new.exists() {
        return;
    }
    let Some(base) = new.parent().and_then(|d| d.parent()) else { return };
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

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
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
        Ok(Self { path: lib.root.display().to_string(), stats: db.stats()?, cache_gen: db.cache_gen()? })
    }
}

#[tauri::command]
async fn library_info(state: State<'_, AppState>) -> R<Option<LibraryInfo>> {
    let Some(lib) = state.lib_opt() else { return Ok(None) };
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

/// Ultima libreria usata, se non è aperta (es. disco esterno scollegato).
#[tauri::command]
fn offline_library(app: AppHandle, state: State<'_, AppState>) -> Option<String> {
    if state.lib_opt().is_some() {
        return None;
    }
    load_config(&app).library.map(|p| p.display().to_string())
}

#[tauri::command]
fn apple_library_path() -> Option<String> {
    applephotos::default_library().map(|p| p.display().to_string())
}

/// Apre (o crea) una libreria. Può stare ovunque, anche su un disco esterno.
#[tauri::command]
async fn open_library(app: AppHandle, state: State<'_, AppState>, path: String, create: Option<bool>) -> R<LibraryInfo> {
    let mut p = PathBuf::from(path.trim());
    if !p.join("library.db").exists() {
        if !create.unwrap_or(true) {
            return Err(tr!(NotALibrary, path = p.display()));
        }
        // Una cartella già piena (non vuota) non diventa una libreria: la si crea dentro.
        let non_empty = p.is_dir() && std::fs::read_dir(&p).map(|mut d| d.next().is_some()).unwrap_or(false);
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
    let lib = blocking({
        let p = p.clone();
        let app = app.clone();
        move || {
            let lib = Library::open(&p)?;
            stop_faces(&app);
            Ok(lib)
        }
    })
    .await?;
    state.set_lib(lib);
    let l = state.lib()?;
    maintenance(&app, l.clone());
    save_config(&app, &Config { library: Some(p.clone()) });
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
async fn set_text(state: State<'_, AppState>, id: i64, title: Option<String>, caption: Option<String>) -> R<()> {
    with_db(&state, move |db| db.set_text(id, title.as_deref(), caption.as_deref())).await
}

#[tauri::command]
async fn set_taken_at(state: State<'_, AppState>, ids: Vec<i64>, at: Option<i64>, shift: Option<i64>) -> R<()> {
    with_db(&state, move |db| db.set_taken_at(&ids, at, shift.unwrap_or(0))).await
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
    blocking(move || Ok(lib.backups().into_iter().map(|(name, size)| BackupInfo { name, size }).collect())).await
}

#[tauri::command]
async fn backup_now(state: State<'_, AppState>) -> R<String> {
    let lib = state.lib()?;
    blocking(move || {
        let path = lib.root.join("library.db");
        let p = lib.reader().backup(&path, "manuale")?;
        Ok(p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
    })
    .await
}

/// Ripristina un backup del catalogo: chiude la libreria, sostituisce il
/// catalogo (conservando quello attuale tra i backup) e la riapre.
#[tauri::command]
async fn restore_backup(app: AppHandle, state: State<'_, AppState>, name: String) -> R<LibraryInfo> {
    let root = state.lib()?.root.clone();
    // Nessun import può partire durante il ripristino (flag preso, non solo
    // controllato), né verifiche o export.
    let _import = hold(&state.importing, tr!(WaitImportRestore))?;
    let _switch = state.begin_switch_during_import()?;
    blocking({
        let app = app.clone();
        move || {
            stop_faces(&app);
            Ok(())
        }
    })
    .await?;
    *state.lib.write().unwrap_or_else(|p| p.into_inner()) = None;
    let r = blocking({
        let root = root.clone();
        move || Library::restore_backup(&root, &name)
    })
    .await;
    // Si riapre comunque, anche se il ripristino non è riuscito.
    let lib = blocking(move || Library::open(&root)).await?;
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
async fn create_album(state: State<'_, AppState>, name: String, parent: Option<i64>, folder: Option<bool>) -> R<i64> {
    with_db(&state, move |db| db.create_album(&name, parent, folder.unwrap_or(false), now(), None)).await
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
async fn set_album_sort(state: State<'_, AppState>, album: i64, sort: photocore::db::AlbumSort) -> R<()> {
    with_db(&state, move |db| db.set_album_sort(album, sort)).await
}

#[tauri::command]
async fn reorder_album(state: State<'_, AppState>, album: i64, ids: Vec<i64>, before: Option<i64>) -> R<()> {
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
    let when = if restore.unwrap_or(false) { None } else { Some(now()) };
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

/// Ferma l'analisi dei volti e aspetta che finisca (cambio di libreria).
/// Bloccante: va chiamata fuori dal runtime async. Se l'analisi non si
/// ferma in tempo, sarà lei a ripartire sulla nuova libreria quando finisce
/// (vedi `faces::start_scan`).
fn stop_faces(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.faces_cancel.store(true, Ordering::SeqCst);
    for _ in 0..300 {
        if !state.faces_running.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Manutenzione all'apertura, in background: file temporanei rimasti da
/// operazioni interrotte, copie di lavoro degli editor non più usate,
/// pulizia del cestino e della cache delle anteprime, poi l'analisi dei
/// volti. I backup del catalogo si fanno prima delle migrazioni e di ogni
/// import (oltre a quelli manuali); la verifica degli originali è nella
/// "Verifica libreria".
fn maintenance(app: &AppHandle, lib: Arc<Library>) {
    let app = app.clone();
    std::thread::spawn(move || {
        let (n, bytes) = lib.sweep_temps();
        if n > 0 {
            log::info!("{n} file temporanei rimasti eliminati ({bytes} byte)");
        }
        let (n, bytes) = lib.expire_edit_copies(photocore::library::EDIT_COPY_MAX_AGE);
        if n > 0 {
            log::info!("{n} copie di lavoro non più usate eliminate ({bytes} byte)");
        }
        if let Err(err) = lib.empty_trash(Some(TRASH_DAYS * 86_400)) {
            log::warn!("pulizia del cestino non riuscita: {err:#}");
        }
        lib.trim_previews(photocore::library::PREVIEW_CACHE_MAX);
        faces::start_scan(&app, lib);
    });
}

#[tauri::command]
async fn set_adjustments(state: State<'_, AppState>, id: i64, json: Option<String>) -> R<()> {
    let lib = state.lib()?;
    blocking(move || lib.set_adjustments(id, json.as_deref())).await
}

#[tauri::command]
async fn set_location(state: State<'_, AppState>, ids: Vec<i64>, lat: Option<f64>, lon: Option<f64>) -> R<()> {
    with_db(&state, move |db| db.set_location(&ids, lat, lon)).await
}

/// Esegue un import (cartella, Apple Foto, recupero degli orfani): uno alla
/// volta, mai durante un cambio di libreria; l'avanzamento arriva come
/// evento "import-progress"; alla fine riparte l'analisi dei volti.
async fn run_import<T: Send + 'static>(
    app: AppHandle,
    state: State<'_, AppState>,
    job: impl FnOnce(&Library, &AtomicBool, &mut dyn FnMut(&Progress)) -> anyhow::Result<T> + Send + 'static,
) -> R<T> {
    let lib = state.lib()?;
    let _import = hold(&state.importing, tr!(ImportRunning))?;
    if state.switching.load(Ordering::SeqCst) {
        return Err(tr!(LibraryBusy).into());
    }
    state.cancel.store(false, Ordering::SeqCst);
    let cancel = state.cancel.clone();
    let emitter = app.clone();
    let res = blocking({
        let lib = lib.clone();
        move || job(&lib, &cancel, &mut |p: &Progress| {
            let _ = emitter.emit("import-progress", p);
        })
    })
    .await;
    faces::start_scan(&app, lib);
    res
}

#[tauri::command]
async fn import_folder(app: AppHandle, state: State<'_, AppState>, path: String) -> R<Progress> {
    run_import(app, state, move |lib, cancel, on| import::import_folder(lib, &PathBuf::from(path), cancel, on)).await
}

#[tauri::command]
async fn import_apple(app: AppHandle, state: State<'_, AppState>, path: Option<String>) -> R<AppleImportReport> {
    let src = path
        .map(PathBuf::from)
        .or_else(applephotos::default_library)
        .ok_or(tr!(AppleLibraryNotFound))?;
    run_import(app, state, move |lib, cancel, on| applephotos::import_apple_photos(lib, &src, cancel, on)).await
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
    run_import(app, state, |lib, cancel, on| lib.recover_orphans(cancel, on)).await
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
    let r = std::process::Command::new("open").arg("-R").arg(&canon).spawn();
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("explorer").arg(format!("/select,{}", canon.display())).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(canon.parent().unwrap_or(&canon)).spawn();
    r.map(|_| ()).map_err(e)
}

#[derive(Serialize)]
struct UpdateInfo {
    version: String,
    notes: Option<String>,
}

/// Controlla se su GitHub c'è una versione più recente (firmata).
#[tauri::command]
async fn check_update(app: AppHandle) -> R<Option<UpdateInfo>> {
    use tauri_plugin_updater::UpdaterExt;
    let up = app.updater().map_err(e)?.check().await.map_err(e)?;
    Ok(up.map(|u| UpdateInfo { version: u.version, notes: u.body }))
}

/// Scarica e installa l'aggiornamento, poi riavvia l'app.
#[tauri::command]
async fn install_update(app: AppHandle) -> R<()> {
    use tauri_plugin_updater::UpdaterExt;
    let Some(up) = app.updater().map_err(e)?.check().await.map_err(e)? else {
        return Err(tr!(NoUpdate).into());
    };
    let a = app.clone();
    let mut got = 0u64;
    up.download_and_install(
        move |chunk, total| {
            got += chunk as u64;
            let _ = a.emit("update-progress", (got, total));
        },
        || {},
    )
    .await
    .map_err(e)?;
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
    job: impl FnOnce(&Library, &AtomicBool, photocore::export::OnExportProgress) -> anyhow::Result<photocore::export::ExportProgress> + Send + 'static,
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
    run_export(app, state, move |lib, cancel, on| photocore::export::export(lib, &ids, &PathBuf::from(dest), &options, cancel, on)).await
}

/// Esporta tutta la libreria (tranne il cestino, nascosti compresi):
/// originali identici in cartelle anno/mese, con XMP, data dei file, video
/// delle Live Photo.
#[tauri::command]
async fn export_library(app: AppHandle, state: State<'_, AppState>, dest: String) -> R<photocore::export::ExportProgress> {
    run_export(app, state, move |lib, cancel, on| photocore::export::export_library(lib, &PathBuf::from(dest), cancel, on)).await
}

#[tauri::command]
fn cancel_export(state: State<'_, AppState>) {
    if let Some(c) = state.export_job.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        c.store(true, Ordering::SeqCst);
    }
}

#[derive(Serialize)]
struct RebuildReport {
    /// Nomi dei file degli originali danneggiati.
    bad: Vec<String>,
}

#[derive(Serialize, Clone)]
struct RebuildProgress {
    /// "verify" | "caches"
    phase: &'static str,
    done: usize,
    total: usize,
}

/// Verifica completa: rilegge tutti gli originali, poi rigenera tutte le
/// cache (miniature, anteprime, copie di lavoro) senza svuotarle prima.
/// Avanzamento con l'evento "rebuild-progress"; si ferma con `cancel_rebuild`.
#[tauri::command]
async fn rebuild_library(app: AppHandle, state: State<'_, AppState>) -> R<RebuildReport> {
    let lib = state.lib()?;
    let _rebuild = hold(&state.rebuilding, tr!(RebuildRunning))?;
    if state.switching.load(Ordering::SeqCst) {
        return Err(tr!(LibraryBusy).into());
    }
    let cancel = state.rebuild_cancel.clone();
    cancel.store(false, Ordering::SeqCst);
    blocking(move || {
        let last = std::sync::Mutex::new(std::time::Instant::now() - std::time::Duration::from_secs(1));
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
        let bad = lib.rebuild(&cancel, &emit)?;
        // Nomi dei file, non codici: è quello che l'utente può riconoscere.
        let db = lib.reader();
        let bad = bad.iter().map(|h| db.name_for_hash(h)).collect::<anyhow::Result<_>>()?;
        Ok(RebuildReport { bad })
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

/// Interface language, from the OS preferences: the first preferred
/// language that PhotoApp supports (as macOS does for the system-provided
/// parts of the app), otherwise English. On macOS this also honours the
/// per-app language chosen in System Settings.
fn detect_lang() -> Lang {
    Lang::pick(sys_locale::get_locales())
}

/// Language code of the interface: "en", "it", "fr", "de", "es", "pt", "uk" or "ru".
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
    // Barra dei menu macOS con le voci nella lingua dell'interfaccia (quella
    // predefinita di Tauri è solo in inglese). Altrove non c'è barra dei menu.
    #[cfg(target_os = "macos")]
    let builder = builder.menu(menu::build).on_menu_event(|app, event| {
        if event.id() == menu::EXPORT_LIBRARY {
            let _ = app.emit("menu-export-library", ());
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
        })
        .register_asynchronous_uri_scheme_protocol("media", |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            // Le richieste più recenti per prime (vedi media::submit).
            media::submit(move || responder.respond(media::handle(&app, &req)));
        })
        .setup(|app| {
            migrate_config(app.handle());
            // Riapre l'ultima libreria usata, se raggiungibile (es. disco esterno collegato).
            if let Some(path) = load_config(app.handle()).library {
                if path.join("library.db").exists() {
                    if let Ok(lib) = Library::open(&path) {
                        let state = app.state::<AppState>();
                        state.set_lib(lib);
                        if let Ok(l) = state.lib() {
                            maintenance(app.handle(), l);
                        }
                    }
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_lang, library_info, default_library_path, offline_library, apple_library_path, search, shot_info,
            set_text, set_taken_at, set_screenshot, backups, backup_now, restore_backup, orphans, recover_orphans, delete_orphans, move_album, set_album_sort, reorder_album, set_album_cover, set_use_original, reveal, check_update, install_update, open_library, grid, grid_ids, map_points,
            asset, albums, create_album, rename_album, delete_album, add_to_album, remove_from_album,
            set_favorite, set_hidden, trash, purge, empty_trash, set_adjustments, set_location, import_folder,
            import_apple, cancel_import, export, cancel_export, rebuild_library, cancel_rebuild, export_library,
            external_editors, open_in_editor, faces::remove_from_person,
            faces::faces_status, faces::faces_enable, faces::persons, faces::person_grid, faces::name_person,
            faces::merge_persons, faces::hide_person, faces::asset_faces, faces::set_face_person
        ])
        .run(tauri::generate_context!())
        .expect("errore all'avvio di PhotoApp");
}
