//! Shell Tauri: espone il motore `photocore` all'interfaccia.

mod editors;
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
}

type R<T> = Result<T, String>;

/// Messaggio d'errore leggibile (con le cause, senza dettagli di debug).
fn e<E: std::fmt::Display>(err: E) -> String {
    format!("{err:#}")
}

/// Esegue lavoro bloccante (disco, decodifica) fuori dal runtime async.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> R<T> {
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

fn now() -> i64 {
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
    state.set_lib(lib);
    if let Ok(l) = state.lib() {
        purge_expired(l);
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

fn purge_expired(lib: Arc<Library>) {
    std::thread::spawn(move || {
        if let Err(err) = lib.empty_trash(Some(TRASH_DAYS * 86_400)) {
            eprintln!("pulizia del cestino non riuscita: {err:#}");
        }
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
    let cancel = state.cancel.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        import::import_folder(&lib, &PathBuf::from(path), &cancel, &mut |p: &Progress| {
            let _ = app.emit("import-progress", p);
        })
    })
    .await;
    state.importing.store(false, Ordering::SeqCst);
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
    let cancel = state.cancel.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        applephotos::import_apple_photos(&lib, &src, &cancel, &mut |p: &Progress| {
            let _ = app.emit("import-progress", p);
        })
    })
    .await;
    state.importing.store(false, Ordering::SeqCst);
    res.map_err(e)?.map_err(|err| format!("{err:#}"))
}

#[tauri::command]
fn cancel_import(state: State<'_, AppState>) {
    state.cancel.store(true, Ordering::SeqCst);
}

#[tauri::command]
async fn export(state: State<'_, AppState>, ids: Vec<i64>, dest: String) -> R<ExportReport> {
    let lib = state.lib()?;
    blocking(move || Ok(export_each(&lib, &ids, |l, id| l.export(&[id], &PathBuf::from(&dest))))).await
}

#[tauri::command]
async fn export_edited(state: State<'_, AppState>, ids: Vec<i64>, dest: String) -> R<ExportReport> {
    let lib = state.lib()?;
    blocking(move || Ok(export_each(&lib, &ids, |l, id| l.export_edited(&[id], &PathBuf::from(&dest))))).await
}

#[derive(Serialize)]
struct ExportReport {
    done: usize,
    errors: Vec<String>,
}

/// Un elemento che non si riesce a esportare non ferma gli altri.
fn export_each(lib: &Library, ids: &[i64], f: impl Fn(&Library, i64) -> anyhow::Result<usize>) -> ExportReport {
    let mut r = ExportReport { done: 0, errors: vec![] };
    for &id in ids {
        match f(lib, id) {
            Ok(n) => r.done += n,
            Err(err) => {
                let name = lib.asset(id).map(|a| a.filename).unwrap_or_else(|_| format!("#{id}"));
                r.errors.push(format!("{name}: {err:#}"));
            }
        }
    }
    r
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
    tauri::Builder::default()
        // Una sola istanza: due finestre sulla stessa libreria si darebbero
        // fastidio. Riaprendo l'app si porta in primo piano quella già aperta.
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
        })
        .register_asynchronous_uri_scheme_protocol("media", |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            // Pool dedicato: le miniature restano reattive anche durante un
            // import, che occupa il pool globale.
            media_pool().spawn(move || responder.respond(media::handle(&app, &req)));
        })
        .setup(|app| {
            // Riapre l'ultima libreria usata, se raggiungibile (es. disco esterno collegato).
            if let Some(path) = load_config(app.handle()).library {
                if path.join("library.db").exists() {
                    if let Ok(lib) = Library::open(&path) {
                        let state = app.state::<AppState>();
                        state.set_lib(lib);
                        if let Ok(l) = state.lib() {
                            purge_expired(l);
                        }
                    }
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            library_info, default_library_path, offline_library, apple_library_path, open_library, grid, grid_ids, map_points,
            asset, albums, create_album, rename_album, delete_album, add_to_album, remove_from_album,
            set_favorite, set_hidden, trash, purge, empty_trash, set_adjustments, set_location, import_folder,
            import_apple, cancel_import, export, export_edited, verify, external_editors, open_in_editor
        ])
        .run(tauri::generate_context!())
        .expect("errore all'avvio di PhotoApp");
}
