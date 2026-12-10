//! Shell Tauri: espone il motore `photocore` all'interfaccia.

mod editors;
mod faces;
mod media;

use photocore::applephotos::{self, AppleImportReport};
use photocore::db::{Album, AssetDetail, Filter, GridItem, MapPoint, Stats};
use photocore::import::{self, Progress};
use photocore::Library;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use tauri::{AppHandle, Emitter, Manager, State};

pub struct AppState {
    lib: RwLock<Option<Arc<Library>>>,
    cancel: Arc<AtomicBool>,
    importing: AtomicBool,
    export_cancel: Arc<AtomicBool>,
    faces_running: AtomicBool,
    faces_cancel: Arc<AtomicBool>,
    faces_models: std::sync::Mutex<Option<Arc<photocore::faces::FaceModels>>>,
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

impl AppState {
    fn lib_opt(&self) -> Option<Arc<Library>> {
        self.lib.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
    pub fn lib(&self) -> R<Arc<Library>> {
        self.lib_opt().ok_or_else(|| "Nessuna libreria aperta".to_string())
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
            eprintln!("impossibile salvare la configurazione: {err}");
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
}

#[tauri::command]
fn library_info(state: State<'_, AppState>) -> R<Option<LibraryInfo>> {
    let Some(lib) = state.lib_opt() else { return Ok(None) };
    let stats = lib.reader().stats().map_err(e)?;
    Ok(Some(LibraryInfo { path: lib.root.display().to_string(), stats }))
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
            return Err(format!("«{}» non è una libreria PhotoApp. Per crearne una nuova usa «Crea libreria».", p.display()));
        }
        // Una cartella già piena (non vuota) non diventa una libreria: la si crea dentro.
        let non_empty = p.is_dir() && std::fs::read_dir(&p).map(|mut d| d.next().is_some()).unwrap_or(false);
        if non_empty && p.extension().is_none_or(|e| e != "photoapp") {
            p = p.join("PhotoApp.photoapp");
        } else if p.extension().is_none() {
            p.set_extension("photoapp");
        }
    }
    let lib = Library::open(&p).map_err(e)?;
    let stats = lib.db().stats().map_err(e)?;
    stop_faces(&state);
    state.set_lib(lib);
    if let Ok(l) = state.lib() {
        maintenance(&app, l);
    }
    save_config(&app, &Config { library: Some(p.clone()) });
    Ok(LibraryInfo { path: p.display().to_string(), stats })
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

#[tauri::command]
async fn grid(state: State<'_, AppState>, filter: String, album: Option<i64>) -> R<Vec<GridItem>> {
    let lib = state.lib()?;
    let f = parse_filter(&filter, album);
    blocking(move || lib.reader().grid(f)).await
}

#[tauri::command]
async fn search(state: State<'_, AppState>, query: String) -> R<Vec<GridItem>> {
    let lib = state.lib()?;
    blocking(move || lib.reader().search(&query)).await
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
    state.lib()?.db().set_text(id, title.as_deref(), caption.as_deref()).map_err(e)
}

#[tauri::command]
async fn set_taken_at(state: State<'_, AppState>, ids: Vec<i64>, at: Option<i64>, shift: Option<i64>) -> R<()> {
    state.lib()?.db().set_taken_at(&ids, at, shift.unwrap_or(0)).map_err(e)
}

#[tauri::command]
async fn set_screenshot(state: State<'_, AppState>, ids: Vec<i64>, value: bool) -> R<()> {
    state.lib()?.db().set_screenshot(&ids, value).map_err(e)
}

#[derive(Serialize)]
struct BackupInfo {
    name: String,
    size: u64,
}

#[tauri::command]
async fn backups(state: State<'_, AppState>) -> R<Vec<BackupInfo>> {
    Ok(state.lib()?.backups().into_iter().map(|(name, size)| BackupInfo { name, size }).collect())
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
async fn restore_backup(state: State<'_, AppState>, name: String) -> R<LibraryInfo> {
    if state.importing.load(Ordering::SeqCst) {
        return Err("Attendi la fine dell'import prima di ripristinare un backup".into());
    }
    let root = state.lib()?.root.clone();
    stop_faces(&state);
    *state.lib.write().unwrap_or_else(|p| p.into_inner()) = None;
    let r = blocking({
        let root = root.clone();
        move || Library::restore_backup(&root, &name)
    })
    .await;
    // Si riapre comunque, anche se il ripristino non è riuscito.
    let lib = Library::open(&root).map_err(e)?;
    let stats = lib.db().stats().map_err(e)?;
    state.set_lib(lib);
    r?;
    Ok(LibraryInfo { path: root.display().to_string(), stats })
}

#[tauri::command]
async fn grid_ids(state: State<'_, AppState>, ids: Vec<i64>) -> R<Vec<GridItem>> {
    let lib = state.lib()?;
    blocking(move || lib.reader().grid_ids(&ids)).await
}

#[tauri::command]
async fn map_points(state: State<'_, AppState>) -> R<Vec<MapPoint>> {
    let lib = state.lib()?;
    blocking(move || lib.reader().map_points()).await
}

#[tauri::command]
async fn asset(state: State<'_, AppState>, id: i64) -> R<AssetDetail> {
    state.lib()?.asset(id).map_err(e)
}

#[tauri::command]
async fn albums(state: State<'_, AppState>) -> R<Vec<Album>> {
    state.lib()?.reader().albums().map_err(e)
}

#[tauri::command]
async fn create_album(state: State<'_, AppState>, name: String, parent: Option<i64>, folder: Option<bool>) -> R<i64> {
    state.lib()?.db().create_album(&name, parent, folder.unwrap_or(false), now(), None).map_err(e)
}

#[tauri::command]
async fn rename_album(state: State<'_, AppState>, id: i64, name: String) -> R<()> {
    state.lib()?.db().rename_album(id, &name).map_err(e)
}

#[tauri::command]
async fn delete_album(state: State<'_, AppState>, id: i64) -> R<()> {
    state.lib()?.db().delete_album(id).map_err(e)
}

#[tauri::command]
async fn move_album(state: State<'_, AppState>, id: i64, parent: Option<i64>) -> R<()> {
    state.lib()?.db().move_album(id, parent).map_err(e)
}

#[tauri::command]
async fn set_album_sort(state: State<'_, AppState>, album: i64, sort: photocore::db::AlbumSort) -> R<()> {
    state.lib()?.db().set_album_sort(album, sort).map_err(e)
}

#[tauri::command]
async fn reorder_album(state: State<'_, AppState>, album: i64, ids: Vec<i64>, before: Option<i64>) -> R<()> {
    state.lib()?.db().reorder_album(album, &ids, before).map_err(e)
}

#[tauri::command]
async fn set_album_cover(state: State<'_, AppState>, album: i64, asset: Option<i64>) -> R<()> {
    state.lib()?.db().set_album_cover(album, asset).map_err(e)
}

#[tauri::command]
async fn set_use_original(state: State<'_, AppState>, id: i64, value: bool) -> R<()> {
    state.lib()?.db().set_use_original(id, value).map_err(e)
}

#[tauri::command]
async fn add_to_album(state: State<'_, AppState>, album: i64, ids: Vec<i64>) -> R<()> {
    state.lib()?.db().add_to_album(album, &ids).map_err(e)
}

#[tauri::command]
async fn remove_from_album(state: State<'_, AppState>, album: i64, ids: Vec<i64>) -> R<()> {
    state.lib()?.db().remove_from_album(album, &ids).map_err(e)
}

#[tauri::command]
async fn set_favorite(state: State<'_, AppState>, ids: Vec<i64>, value: bool) -> R<()> {
    state.lib()?.db().set_favorite(&ids, value).map_err(e)
}

#[tauri::command]
async fn set_hidden(state: State<'_, AppState>, ids: Vec<i64>, value: bool) -> R<()> {
    state.lib()?.db().set_hidden(&ids, value).map_err(e)
}

#[tauri::command]
async fn trash(state: State<'_, AppState>, ids: Vec<i64>, restore: Option<bool>) -> R<()> {
    let when = if restore.unwrap_or(false) { None } else { Some(now()) };
    state.lib()?.db().trash(&ids, when).map_err(e)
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

/// Originali ricontrollati a caso a ogni apertura.
const SAMPLE_VERIFY: usize = 40;

/// Ferma l'analisi dei volti e aspetta che finisca (cambio di libreria).
fn stop_faces(state: &AppState) {
    state.faces_cancel.store(true, Ordering::SeqCst);
    for _ in 0..300 {
        if !state.faces_running.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Manutenzione all'apertura, in background: pulizia del cestino, backup
/// giornaliero del catalogo e controllo a campione degli originali (se
/// qualcosa non torna, l'interfaccia riceve l'evento "integrity-warning").
fn maintenance(app: &AppHandle, lib: Arc<Library>) {
    let app = app.clone();
    std::thread::spawn(move || {
        if let Err(err) = lib.empty_trash(Some(TRASH_DAYS * 86_400)) {
            eprintln!("pulizia del cestino non riuscita: {err:#}");
        }
        if let Err(err) = lib.backup_if_due() {
            eprintln!("backup del catalogo non riuscito: {err:#}");
        }
        match lib.verify_sample(SAMPLE_VERIFY) {
            Ok(bad) if !bad.is_empty() => {
                let _ = app.emit("integrity-warning", bad.len());
            }
            Ok(_) => {}
            Err(err) => eprintln!("controllo a campione non riuscito: {err:#}"),
        }
        faces::start_scan(&app, lib);
    });
}

#[tauri::command]
async fn set_adjustments(state: State<'_, AppState>, id: i64, json: Option<String>) -> R<()> {
    state.lib()?.db().set_adjustments(id, json.as_deref()).map_err(e)
}

#[tauri::command]
async fn set_location(state: State<'_, AppState>, ids: Vec<i64>, lat: Option<f64>, lon: Option<f64>) -> R<()> {
    state.lib()?.db().set_location(&ids, lat, lon).map_err(e)
}

fn begin_import(state: &AppState) -> R<()> {
    if state.importing.swap(true, Ordering::SeqCst) {
        return Err("Un import è già in corso".into());
    }
    state.cancel.store(false, Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
async fn import_folder(app: AppHandle, state: State<'_, AppState>, path: String) -> R<Progress> {
    let lib = state.lib()?;
    begin_import(&state)?;
    let app_after = app.clone();
    let cancel = state.cancel.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        import::import_folder(&lib, &PathBuf::from(path), &cancel, &mut |p: &Progress| {
            let _ = app.emit("import-progress", p);
        })
    })
    .await;
    state.importing.store(false, Ordering::SeqCst);
    if let Ok(l) = state.lib() {
        faces::start_scan(&app_after, l);
    }
    res.map_err(e)?.map_err(|err| format!("{err:#}"))
}

#[tauri::command]
async fn import_apple(app: AppHandle, state: State<'_, AppState>, path: Option<String>) -> R<AppleImportReport> {
    let lib = state.lib()?;
    let src = path
        .map(PathBuf::from)
        .or_else(applephotos::default_library)
        .ok_or("Libreria Apple Foto non trovata")?;
    begin_import(&state)?;
    let app_after = app.clone();
    let cancel = state.cancel.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        applephotos::import_apple_photos(&lib, &src, &cancel, &mut |p: &Progress| {
            let _ = app.emit("import-progress", p);
        })
    })
    .await;
    state.importing.store(false, Ordering::SeqCst);
    if let Ok(l) = state.lib() {
        faces::start_scan(&app_after, l);
    }
    res.map_err(e)?.map_err(|err| format!("{err:#}"))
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
    let lib = state.lib()?;
    begin_import(&state)?;
    let app_after = app.clone();
    let cancel = state.cancel.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        lib.recover_orphans(&cancel, &mut |p: &Progress| {
            let _ = app.emit("import-progress", p);
        })
    })
    .await;
    state.importing.store(false, Ordering::SeqCst);
    if let Ok(l) = state.lib() {
        faces::start_scan(&app_after, l);
    }
    res.map_err(e)?.map_err(|err| format!("{err:#}"))
}

#[tauri::command]
async fn delete_orphans(state: State<'_, AppState>) -> R<(usize, u64)> {
    if state.importing.load(Ordering::SeqCst) {
        return Err("Attendi la fine dell'import".into());
    }
    let lib = state.lib()?;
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
        return Err("percorso non consentito".into());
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
        return Err("nessun aggiornamento disponibile".into());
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

/// Export con opzioni; l'avanzamento arriva come evento "export-progress".
#[tauri::command]
async fn export(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Vec<i64>,
    dest: String,
    options: photocore::export::ExportOptions,
) -> R<photocore::export::ExportProgress> {
    let lib = state.lib()?;
    let cancel = state.export_cancel.clone();
    cancel.store(false, Ordering::SeqCst);
    blocking(move || {
        photocore::export::export(&lib, &ids, &PathBuf::from(dest), &options, &cancel, &mut |p| {
            let _ = app.emit("export-progress", p);
        })
    })
    .await
}

#[tauri::command]
fn cancel_export(state: State<'_, AppState>) {
    state.export_cancel.store(true, Ordering::SeqCst);
}

#[tauri::command]
async fn verify(state: State<'_, AppState>) -> R<Vec<String>> {
    let lib = state.lib()?;
    // Nomi dei file, non codici: è quello che l'utente può riconoscere.
    blocking(move || {
        let bad = lib.verify_all()?;
        let db = lib.reader();
        bad.iter()
            .map(|h| Ok(db.filename_for_hash(h)?.unwrap_or_else(|| h[..12.min(h.len())].to_string())))
            .collect()
    })
    .await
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

fn media_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 6);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .thread_name(|i| format!("media-{i}"))
            .panic_handler(|_| eprintln!("panic nel protocollo media"))
            .build()
            .expect("pool media")
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // TLS per i download (aggiornamenti e modelli dei volti): lo stesso
    // fornitore che usa il plugin degli aggiornamenti.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    tauri::Builder::default()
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
            export_cancel: Arc::new(AtomicBool::new(false)),
            faces_running: AtomicBool::new(false),
            faces_cancel: Arc::new(AtomicBool::new(false)),
            faces_models: std::sync::Mutex::new(None),
        })
        .register_asynchronous_uri_scheme_protocol("media", |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            // Pool dedicato: le miniature restano reattive anche durante un
            // import, che occupa il pool globale.
            media_pool().spawn(move || responder.respond(media::handle(&app, &req)));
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
            library_info, default_library_path, offline_library, apple_library_path, search, shot_info,
            set_text, set_taken_at, set_screenshot, backups, backup_now, restore_backup, orphans, recover_orphans, delete_orphans, move_album, set_album_sort, reorder_album, set_album_cover, set_use_original, reveal, check_update, install_update, open_library, grid, grid_ids, map_points,
            asset, albums, create_album, rename_album, delete_album, add_to_album, remove_from_album,
            set_favorite, set_hidden, trash, purge, empty_trash, set_adjustments, set_location, import_folder,
            import_apple, cancel_import, export, cancel_export, verify, external_editors, open_in_editor,
            faces::faces_status, faces::faces_enable, faces::persons, faces::person_grid, faces::name_person,
            faces::merge_persons, faces::hide_person, faces::asset_faces, faces::set_face_person
        ])
        .run(tauri::generate_context!())
        .expect("errore all'avvio di PhotoApp");
}
