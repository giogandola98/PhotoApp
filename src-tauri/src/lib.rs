//! Tauri shell: exposes the `photocore` engine to the UI.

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
    /// Opening a library or restoring a backup in progress: no imports,
    /// verifications or exports while the library changes.
    switching: AtomicBool,
    /// Cancellation of the running export (one at a time; `None` = none).
    export_job: std::sync::Mutex<Option<Arc<AtomicBool>>>,
    faces_running: AtomicBool,
    faces_cancel: Arc<AtomicBool>,
    faces_models: std::sync::Mutex<Option<Arc<photocore::faces::FaceModels>>>,
    rebuilding: AtomicBool,
    rebuild_cancel: Arc<AtomicBool>,
    /// Why the last library did not open at startup (damaged catalog,
    /// library in use elsewhere…): the UI shows it as is, with the error kind
    /// if the UI handles it separately (see `photocore::error::ErrorKind`).
    open_error: std::sync::Mutex<Option<(String, Option<&'static str>)>>,
    /// The user confirmed quitting with a job running.
    quit_confirmed: AtomicBool,
    /// Background jobs without a flag of their own (see `jobs`).
    jobs: jobs::JobRegistry,
    /// Backup scheduling (see `backup`).
    backup: backup::Scheduler,
}

pub(crate) type R<T> = Result<T, String>;

/// Readable error message (with causes, without debug details).
pub(crate) fn e<E: std::fmt::Display>(err: E) -> String {
    format!("{err:#}")
}

/// Message of an error with its kind in front (`[no_space] …`, see
/// `photocore::error::with_code`), if it has one: the UI recognizes it (e.g.
/// to offer "Import anyway") and strips it before showing it.
pub(crate) fn coded_err(err: anyhow::Error) -> String {
    match photocore::error::kind_of(&err) {
        Some(k) => photocore::error::with_code(k, &format!("{err:#}")),
        None => format!("{err:#}"),
    }
}

/// Runs blocking work (disk, decoding) outside the async runtime.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> R<T> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(e)?
        .map_err(e)
}

/// Work on the write connection, outside the async runtime: the connection
/// can be held by an import batch for a few seconds.
pub(crate) async fn with_db<T: Send + 'static>(
    state: &State<'_, AppState>,
    f: impl FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
) -> R<T> {
    let lib = state.lib()?;
    blocking(move || f(&lib.db())).await
}

/// Catalog read, outside the async runtime.
pub(crate) async fn with_reader<T: Send + 'static>(
    state: &State<'_, AppState>,
    f: impl FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
) -> R<T> {
    let lib = state.lib()?;
    blocking(move || f(&lib.reader())).await
}

/// Grid in binary form (see `photocore::db::grid_bytes`).
pub(crate) fn grid_response(
    items: anyhow::Result<Vec<photocore::db::GridItem>>,
) -> anyhow::Result<Response> {
    Ok(Response::new(photocore::db::grid_bytes(&items?)?))
}

/// An "operation in progress" flag taken with `swap`: released on drop, even
/// if the command ends with an error.
struct Held<'a>(&'a AtomicBool);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Takes `flag` (error `busy` if already taken).
fn hold<'a>(flag: &'a AtomicBool, busy: &str) -> R<Held<'a>> {
    if flag.swap(true, Ordering::SeqCst) {
        return Err(busy.to_string());
    }
    Ok(Held(flag))
}

/// Running export: frees the slot on drop.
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

    /// To open another library or restore a backup: nothing else must work
    /// on the current library. The flag is taken first, then the others are
    /// checked (which in turn check this one after taking their own): no
    /// window between check and action.
    /// Like `begin_switch`, for whoever already holds the import flag.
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

    /// Starts an export with its cancellation (one at a time).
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

    /// Import, export, verification or library switch in progress.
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
    /// The library could not be (re)opened: the error is kept for the
    /// "library cannot be opened" screen (see `offline_library`) and the UI
    /// switches to it ("library-offline" event).
    fn offline_after(&self, app: &AppHandle, err: &anyhow::Error) {
        *self.open_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(open_error_of(err));
        let _ = app.emit("library-offline", ());
    }

    /// Opening `path` failed: if it is the configured library and none is
    /// open (the "Retry" button), the reason becomes that of the "library
    /// cannot be opened" screen; `None`: unreachable.
    /// On every error branch, so the reason of a previous attempt does not
    /// linger.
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
        // The previous library no longer works in the background.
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

    /// Removes the open library and waits until nobody else uses it
    /// (background maintenance, face analysis, running commands), up to
    /// `timeout`; then closes it (session closed in the catalog). First it
    /// marks it as closing: maintenance stops deleting and backing up.
    /// Blocking. If someone still holds it, it is put back in place
    /// (reopened) and false is returned.
    fn close_lib(&self, app: &AppHandle, timeout: std::time::Duration) -> bool {
        let Some(old) = self.lib.write().unwrap_or_else(|p| p.into_inner()).take() else {
            return true;
        };
        old.close();
        let started = std::time::Instant::now();
        while Arc::strong_count(&old) > 1 {
            if started.elapsed() > timeout {
                let root = old.root.clone();
                // Whoever still holds it will close it later: it must not close
                // the session of the one opening in its place.
                old.abandon();
                drop(old);
                // A new instance on the same folder (the lock is shared within
                // the same process): the old one stays closed. Maintenance
                // (stopped with the old one) restarts.
                match Library::open(&root) {
                    Ok(lib) => {
                        self.set_lib(lib);
                        if let Some(l) = self.lib_opt() {
                            maintenance(app, l);
                        }
                    }
                    Err(err) => {
                        log::warn!("{}: library not reopened: {err:#}", root.display());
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

/// How long to wait for maintenance or a running command to release the
/// library before replacing its catalog.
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

/// Identifier used up to 0.1.1: the configuration (last opened library) is
/// taken from there the first time.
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
            log::warn!("cannot save the configuration: {err}");
        }
    }
}

/// Message and kind of an open error, for `open_error`.
fn open_error_of(err: &anyhow::Error) -> (String, Option<&'static str>) {
    (
        format!("{err:#}"),
        photocore::error::kind_of(err).map(|k| k.code()),
    )
}

/// Is the library requested by the UI the configured one (the last used)?
/// Only for that one are backups and restore offered from outside.
fn is_configured(configured: Option<&std::path::Path>, requested: &str) -> bool {
    configured.is_some_and(|c| c == std::path::Path::new(requested))
}

/// A failed opening is remembered for the "library cannot be opened" screen
/// only if no library is open and it was the configured one (the "Retry"
/// button): the reason and the restore stay.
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
    /// To append to `media://` URLs: changes when the images cached in the
    /// webview are no longer valid (deletions, restore, verification).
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
    /// Error of the opening at startup; `None` if the library is not
    /// reachable (e.g. external disk unplugged).
    error: Option<String>,
    /// Error kind: "locked" (open elsewhere) or "too_new" (newer PhotoApp
    /// version): there, restoring a backup does not help and is not offered.
    kind: Option<&'static str>,
}

/// Last used library, if not open: unreachable or cannot be opened (with the
/// reason).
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

/// The UI can request backups and restore only for the configured library
/// (the one that did not open), never for an arbitrary path.
fn configured_library(app: &AppHandle, path: &str) -> R<PathBuf> {
    match load_config(app).library {
        Some(lib) if is_configured(Some(&lib), path) => Ok(lib),
        _ => Err(tr!(PathNotAllowed).into()),
    }
}

/// Catalog backups of a library that does not open (see `offline_library`).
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

/// Restores a catalog backup of a library that does not open, then opens
/// it. With a library open, `restore_backup` is used.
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
    // Meanwhile (before taking the flags) an opening might have succeeded:
    // never a restore under an open library.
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
            // Restored but cannot be opened: the screen with the reason stays.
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

/// Opens (or creates) a library. It can be anywhere, even on an external disk.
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
            // Folder that does not exist (disk unplugged): unreachable;
            // otherwise the reason is that it is not a library.
            let err = p.exists().then(|| anyhow::anyhow!(msg.clone()));
            state.note_open_failure(&app, &p, err.as_ref());
            return Err(msg);
        }
        // An already filled (non-empty) folder does not become a library: it is created inside.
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
    // The same library already open: no second instance on the same catalog.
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
            // Before opening: the library to open may be the backup a run is
            // writing to (opening it detaches it and the run would replace
            // the catalog under the new library).
            // If a job does not stop in time, the library does not open: it
            // might still be writing to the folder to open.
            anyhow::ensure!(stop_background(&app), tr!(BackgroundBusy));
            Library::open(&p)
        }
    })
    .await
    .unwrap_or_else(|join| Err(anyhow::anyhow!("{}: {join}", tr!(InternalError))));
    let lib = match opened {
        Ok(l) => l,
        Err(err) => {
            // The library that stays open resumes the face analysis, stopped
            // before trying to open the other one.
            if let Some(cur) = state.lib_opt() {
                faces::start_scan(&app, cur);
            }
            // "Retry" on the library that does not open: the real reason (and
            // the restore, if needed) for the screen, not a separate message.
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

/// Grid: 16 bytes per item (see `photocore::db::grid_bytes`).
#[tauri::command]
async fn grid(state: State<'_, AppState>, filter: String, album: Option<i64>) -> R<Response> {
    let f = parse_filter(&filter, album);
    with_reader(&state, move |db| grid_response(db.grid(f))).await
}

#[tauri::command]
async fn search(state: State<'_, AppState>, query: String) -> R<Response> {
    with_reader(&state, move |db| grid_response(db.search(&query))).await
}

/// Shooting data (read from the file the first time, for photos imported
/// before PhotoApp stored it).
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
    // One at a time with the other backups (see `Library::backup_catalog`).
    blocking(move || {
        let p = lib.backup_catalog("manuale")?;
        Ok(p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default())
    })
    .await
}

/// Restores a catalog backup: closes the library, replaces the catalog
/// (keeping the current one among the backups) and reopens it. First it
/// waits until nobody else uses the library (maintenance, face analysis,
/// running commands): never a catalog replaced under someone still writing
/// to it.
#[tauri::command]
async fn restore_backup(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
) -> R<LibraryInfo> {
    let root = state.lib()?.root.clone();
    // No import can start during the restore (flag taken, not just checked),
    // nor verifications or exports.
    let _import = hold(&state.importing, tr!(WaitImportRestore))?;
    let _switch = state.begin_switch_during_import()?;
    let closed = blocking({
        let app = app.clone();
        move || {
            // Whoever does not stop in time is caught by `close_lib`, which waits.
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
    // Reopen anyway, even if the restore failed. If it does not open, the UI
    // switches to the screen with the reason and the restore.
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

/// Deletes permanently (from the trash): returns [items, bytes freed].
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

/// Like Apple Photos: whatever has been in the trash for more than 30 days goes.
const TRASH_DAYS: i64 = 30;

/// Stops the face analysis and the other background jobs and waits for them
/// to finish (library switch), at most about 12 seconds. False if a
/// registered job is still running: the library switch does not start.
/// Blocking: must be called outside the async runtime. If the analysis does
/// not stop in time, it restarts on the new library itself when it finishes
/// (see `faces::start_scan`).
#[must_use]
fn stop_background(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    state.faces_cancel.store(true, Ordering::SeqCst);
    // The other background jobs too (backup, analysis): none must continue
    // on the library being left.
    state.jobs.cancel_all();
    for _ in 0..300 {
        if !state.faces_running.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let idle = state.jobs.wait_idle(std::time::Duration::from_secs(6));
    if !idle {
        log::warn!("background jobs not stopped yet at library switch");
    }
    idle
}

/// Maintenance on open, in the background: jobs deferred from the opening
/// (working copies moved from `cache/edit`, deleted originals left on disk),
/// automatic backup of the catalog only (if the last is older than 24 hours
/// and the catalog has changed; skipped if another backup is running; never
/// originals or cache), temporary files left by interrupted operations,
/// editor working copies no longer used, trash and preview cache cleanup,
/// then the face analysis. The other catalog backups: before format
/// migrations ("prima-della-vN"), before an import (not for an empty catalog
/// nor for a small import after a recent automatic backup), before a
/// restore, and the manual ones. Original verification is in "Verify
/// library". Each step is skipped if the library has been closed in the
/// meantime (restore, library switch).
fn maintenance(app: &AppHandle, lib: Arc<Library>) {
    let app = app.clone();
    std::thread::spawn(move || {
        lib.after_open_maintenance();
        if lib.is_closed() {
            return;
        }
        // Before the trash cleanup: if the automatic backup was due (or there
        // is one from the last 24 hours), the catalog from before the cleanup
        // stays in a backup, as long as backup rotation keeps it. The backup
        // covers only the catalog: originals deleted by the cleanup do not
        // come back by restoring it.
        match lib.auto_backup_if_due() {
            Ok(Some(p)) => log::info!("automatic catalog backup: {}", p.display()),
            Ok(None) => {}
            Err(err) => log::warn!("automatic catalog backup failed: {err:#}"),
        }
        // Backups failing for days: the UI warns.
        if let Some(w) = lib.auto_backup_warning() {
            let _ = app.emit("library-warning", w);
        }
        if lib.is_closed() {
            return;
        }
        let (n, bytes) = lib.sweep_temps();
        if n > 0 {
            log::info!("{n} leftover temporary files deleted ({bytes} bytes)");
        }
        let (n, bytes) = if lib.is_closed() {
            (0, 0)
        } else {
            lib.expire_edit_copies(photocore::library::EDIT_COPY_MAX_AGE)
        };
        if n > 0 {
            log::info!("{n} unused working copies deleted ({bytes} bytes)");
        }
        if let Err(err) = lib.empty_trash(Some(TRASH_DAYS * 86_400)) {
            log::warn!("trash cleanup failed: {err:#}");
        }
        if lib.is_closed() {
            return;
        }
        lib.trim_previews(photocore::library::PREVIEW_CACHE_MAX);
        // Right before: a close that arrived during the cleanup must not find
        // a face analysis that has just started.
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

/// Automatic adjustments ("magic wand") for the editor: does not save, the
/// values go into the sliders.
#[tauri::command]
async fn auto_adjust(
    state: State<'_, AppState>,
    id: i64,
    geometry: Option<String>,
) -> R<photocore::auto::Auto> {
    let lib = state.lib()?;
    // The editor's current geometry (even if not saved yet): only the part
    // of the photo that stays visible is measured.
    let geometry = match geometry.as_deref() {
        None => None,
        Some(j) => Some(
            photocore::edits::Adjustments::parse(j)
                .ok_or_else(|| tr!(AdjustmentsUnreadable).to_string())?,
        ),
    };
    blocking(move || lib.auto_adjust(id, geometry.as_ref())).await
}

/// Auto-enhance of several items, saved for each; progress as the
/// "auto-progress" event ([done, total]).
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
            if done == total
                || last.is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(200))
            {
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

/// Runs an import (folder, Apple Photos, orphan recovery): one at a time,
/// never during a library switch; progress arrives as the "import-progress"
/// event; at the end the face analysis restarts.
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
    // Errors with their kind (e.g. not enough space: the UI offers "Import
    // anyway").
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
    // New photos go into the backup right away.
    state.backup.soon();
    faces::start_scan(&app, lib);
    res
}

/// `force`: imports even if the free space estimate says it is not enough
/// (the user confirmed "Import anyway").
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

/// Warnings to show for the open library: file system without locks,
/// automatic backups failing for days.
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

/// Originals on disk unknown to the catalog: [count, bytes].
#[tauri::command]
async fn orphans(state: State<'_, AppState>) -> R<(usize, u64)> {
    let lib = state.lib()?;
    blocking(move || {
        let o = lib.orphans()?;
        Ok((o.len(), o.iter().map(|x| x.1).sum()))
    })
    .await
}

/// Brings orphans back into the library (like an import, with progress).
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
    // No import starts while orphans are being deleted.
    let _import = hold(&state.importing, tr!(WaitImport))?;
    blocking(move || lib.delete_orphans()).await
}

/// Shows a file in Finder / File Explorer / file manager. Only files inside
/// the open library (e.g. import logs).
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
    // `raw_arg`: File Explorer wants `/select,"path"` as is; with `arg` it
    // does not understand Rust's quotes around the whole argument (paths
    // with spaces).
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

/// Path for File Explorer: `canonicalize` on Windows returns extended paths
/// (`\\?\C:\…`, `\\?\UNC\server\…`) that `explorer /select,` does not
/// understand (it opens the Documents folder).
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

/// `/select,"path"` argument for File Explorer (quotes cannot appear in a
/// file name on Windows).
#[cfg_attr(not(windows), allow(dead_code))]
fn explorer_select_arg(p: &std::path::Path) -> String {
    format!("/select,\"{}\"", explorer_path(p))
}

/// Opens a web address in the system browser (never inside the app). Only
/// http and https: no local files or other protocols.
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

/// http(s) address without spaces or control characters (it cannot become
/// an option or another command).
fn is_web_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        && url.len() > "https://".len()
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '"')
}

/// The user confirmed quitting with a job running.
#[tauri::command]
fn quit_app(app: AppHandle, state: State<'_, AppState>) {
    state.quit_confirmed.store(true, Ordering::SeqCst);
    app.exit(0);
}

/// Quit request ("Quit" menu item or Cmd+Q): with a job running, the UI is
/// asked for confirmation first, otherwise the app quits.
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

/// Maximum time for the update check.
const UPDATE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Maximum time to establish the download connection.
const UPDATE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Download stalled (no bytes received) for longer than this: give up.
const UPDATE_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Maximum time for the whole download: generous, a large file on a slow
/// line must not be interrupted.
const UPDATE_DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2 * 3600);

/// Checks whether GitHub has a newer (signed) version.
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

/// Downloads and installs the update `version` (the one approved by the
/// user: if another one came out in the meantime, it refuses), then restarts
/// the app. Check and download (with a connection timeout and a generous one
/// for the whole file) block nothing; afterwards the library switch flag is
/// taken (no import, export or verification can start) and running jobs are
/// checked again. Before installing, the library is removed from the state
/// and closed, with its session, waiting for whoever still uses it (on
/// Windows the installer can terminate the process); if the installation
/// fails it is reopened.
#[tauri::command]
async fn install_update(app: AppHandle, state: State<'_, AppState>, version: String) -> R<()> {
    use tauri_plugin_updater::UpdaterExt;
    // The restart would interrupt an import or an export midway.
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
    // Only the version the user saw and approved.
    if up.version != version {
        return Err(tr!(UpdateChanged, version = up.version));
    }
    // The download: generous timeout (connection and stalled chunks have
    // their own, see `configure_client`).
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
    // The restart (or the installer) can terminate the process without
    // `Drop`: face analysis stopped, library removed from the state and
    // closed with its session after everyone has released it.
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
        // Someone still uses it: `close_lib` has already reopened it in place.
        return Err(tr!(UpdateBusy).into());
    }
    if let Err(err) = up.install(bytes) {
        // No update: the library is open again as before, with its
        // maintenance.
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

/// Runs an export (one at a time, each with its own cancellation); progress
/// arrives as the "export-progress" event.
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

/// Export of the selected items, with options.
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

/// Exports the whole library (except the trash, hidden included): identical
/// originals in year/month folders, with XMP, file dates, Live Photo videos
/// and (with `edited`, the default) the edited versions.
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
    /// Originals checked.
    checked: usize,
    /// File names of the damaged originals (at most `REPORT_NAMES`).
    bad: Vec<String>,
    /// How many in total.
    bad_count: usize,
    /// File names of the originals that could not be read (at most
    /// `REPORT_NAMES`).
    unreadable: Vec<String>,
    /// How many in total.
    unreadable_count: usize,
    /// Full verification log (`None` if it could not be written).
    log_file: Option<String>,
    /// The catalog could not be updated with the outcome (message).
    mark_error: Option<String>,
    /// The verification log could not be written (message).
    log_error: Option<String>,
    cancelled: bool,
}

/// Names sent to the UI per kind: the full list is in the log.
const REPORT_NAMES: usize = 500;

#[derive(Serialize, Clone)]
struct RebuildProgress {
    /// "verify" | "caches"
    phase: &'static str,
    done: usize,
    total: usize,
}

/// Full verification: rereads all originals and, with `regenerate`,
/// regenerates all caches (thumbnails, previews, working copies) without
/// emptying them first. Progress via the "rebuild-progress" event; stopped
/// with `cancel_rebuild`. The full log goes into `logs/`.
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
        // `None`: the first event goes out at once. (Subtracting from
        // `Instant::now()` can panic on a freshly booted machine.)
        let last = std::sync::Mutex::new(None::<std::time::Instant>);
        let emit = |phase: photocore::library::RebuildPhase, done: usize, total: usize| {
            // At most one event every 100 ms (plus the last of each phase).
            let mut l = last.lock().unwrap_or_else(|p| p.into_inner());
            if done < total && done > 0 && l.is_some_and(|l| l.elapsed().as_millis() < 100) {
                return;
            }
            *l = Some(std::time::Instant::now());
            let phase = match phase {
                photocore::library::RebuildPhase::Verify => "verify",
                photocore::library::RebuildPhase::Caches => "caches",
            };
            let _ = app.emit("rebuild-progress", RebuildProgress { phase, done, total });
        };
        // The verification has already written the log.
        let rep = lib.rebuild(&cancel, regenerate, &emit)?;
        // File names, not codes: that is what the user can recognize. If the
        // catalog does not give the name, the start of the hash: the report
        // is not lost because of it.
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

/// UI language, from the system preferences: the first preferred language
/// PhotoApp supports (as macOS does for the parts of the app provided by the
/// system), otherwise English. On macOS the language chosen for the single
/// app in System Settings applies too.
fn detect_lang() -> Lang {
    Lang::pick(sys_locale::get_locales())
}

/// UI language code: "en", "it", "fr", "de", "es", "pt", "uk" or "ru".
#[tauri::command]
fn app_lang() -> &'static str {
    i18n::lang().code()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    photocore::logging::init();
    i18n::set_lang(detect_lang());
    // TLS for downloads (updates and face models): the same provider the
    // updater plugin uses.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let builder = tauri::Builder::default();
    // Native menu bar with items in the UI language (Tauri's default one is
    // English only). App items reach the UI as "menu-action" with their id.
    let builder = builder.menu(menu::build).on_menu_event(|app, event| {
        let id = event.id().as_ref();
        if id == menu::QUIT {
            request_quit(app);
        } else if let Some(action) = menu::ACTIONS.iter().find(|a| **a == id) {
            let _ = app.emit("menu-action", *action);
        }
    });
    builder
        // Single instance: two windows on the same library would get in each
        // other's way. Reopening the app brings the already open one to the
        // front.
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
            // Most recent requests first (see media::submit).
            media::submit(move || responder.respond(media::handle(&app, &req)));
        })
        .setup(|app| {
            // Log to file too (rotates by itself), to understand problems of
            // users who do not start the app from a terminal.
            if let Ok(dir) = app.path().app_log_dir() {
                if let Err(err) = photocore::logging::log_to_dir(&dir) {
                    log::warn!("file log not available: {err}");
                }
            }
            migrate_config(app.handle());
            backup::start(app.handle());
            // Reopens the last used library, if reachable (e.g. external disk plugged in).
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
                        // The real reason (damaged catalog, in use elsewhere…),
                        // not a generic "unreachable".
                        Err(err) => {
                            log::warn!("{}: library not opened: {err:#}", path.display());
                            *state.open_error.lock().unwrap_or_else(|p| p.into_inner()) =
                                Some(open_error_of(&err));
                        }
                    }
                }
            }
            Ok(())
        })
        // Quit (window closed or Quit) during an import, an export or a
        // verification: the UI is asked for confirmation first.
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
        .expect("error while starting PhotoApp")
        .run(|app, ev| match ev {
            // Last window closed with a job running: as above.
            tauri::RunEvent::ExitRequested {
                api, code: None, ..
            } => {
                let state = app.state::<AppState>();
                if state.job_running() && !state.quit_confirmed.load(Ordering::SeqCst) {
                    api.prevent_exit();
                    let _ = app.emit("quit-requested", ());
                }
            }
            // On quit the process can terminate without the library's
            // `Drop`: the session is closed here (otherwise at the next
            // opening it would appear interrupted, with an extra backup).
            tauri::RunEvent::Exit => {
                let state = app.state::<AppState>();
                // Stop the face analysis first: it must not write after the
                // session is closed.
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

/// Closes the instance replaced by a new one opened on `new_root`. If it is
/// the same folder (reopening from the welcome screen, "Retry" after an
/// unplugged disk, reopening after an update) it is let go: whoever still
/// holds it must not, in the end, close the catalog session that now belongs
/// to the new one.
fn retire(old: &Library, new_root: &std::path::Path) {
    if same_folder(&old.root, new_root) {
        old.abandon();
    } else {
        old.close();
    }
}

/// Same folder, even if written differently (links, `..`).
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

    /// A library replaced by a new instance on the same folder, closed later
    /// by whoever still held it, does not close the new one's session.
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
            "the session stays open"
        );
        // Another folder: the old one is just closed (and in the end closes
        // its own session).
        let other_root = dir.path().join("M.photoapp");
        let other = Library::open(&other_root).unwrap();
        retire(&other, &new.root);
        assert!(other.is_closed());
        drop(other);
        let db = Db::open_reader(&other_root.join("library.db")).unwrap();
        assert_eq!(
            db.meta_get("session_open").unwrap().as_deref(),
            Some("0"),
            "session closed cleanly"
        );
    }

    #[test]
    fn explorer_gets_plain_paths() {
        assert_eq!(
            explorer_path(std::path::Path::new(r"\\?\C:\Photos\L.photoapp\logs\a.txt")),
            r"C:\Photos\L.photoapp\logs\a.txt"
        );
        assert_eq!(
            explorer_path(std::path::Path::new(r"\\?\UNC\nas\photos\a.txt")),
            r"\\nas\photos\a.txt"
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
                r"\\?\C:\My Photos\L.photoapp\logs\a b.txt"
            )),
            r#"/select,"C:\My Photos\L.photoapp\logs\a b.txt""#
        );
    }

    #[test]
    fn restore_and_open_errors_only_for_the_configured_library() {
        let cfg = std::path::Path::new("/Photos/L.photoapp");
        assert!(is_configured(Some(cfg), "/Photos/L.photoapp"));
        assert!(!is_configured(Some(cfg), "/Photos/Other.photoapp"));
        assert!(!is_configured(None, "/Photos/L.photoapp"));
        // "Retry" on the library that does not open: the reason stays.
        assert!(records_open_error(false, Some(cfg), cfg));
        // A library open, or another folder: nothing remembered.
        assert!(!records_open_error(true, Some(cfg), cfg));
        assert!(!records_open_error(
            false,
            Some(cfg),
            std::path::Path::new("/Elsewhere")
        ));
        assert!(!records_open_error(false, None, cfg));
        let (msg, kind) = open_error_of(&photocore::error::coded(
            photocore::error::ErrorKind::Locked,
            "in use",
        ));
        assert_eq!((msg.as_str(), kind), ("in use", Some("locked")));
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
