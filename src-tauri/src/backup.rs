//! Backup in the app: background scheduling and commands for the UI. The
//! engine is in the `photobackup` crate.
//!
//! When a run starts (only with the app open, one destination at a time):
//! - after the maintenance on launch and after each import;
//! - every 15 minutes (if the catalog has not changed the run is short: no
//!   catalog copy, only the working copies and the deletions);
//! - when a disk becomes reachable again (checked every 60 seconds; network
//!   destinations, like S3, are checked only before a run);
//! - on request ("Back up now").
//!
//! After an error, retries use waits that double (up to one hour).

use crate::jobs::JobKind;
use crate::keychain::Keychain;
use crate::{blocking, AppState, R};
use photobackup::connect::{self, SecretKind, Secrets};
use photobackup::engine::Phase;
use photobackup::secrecy::SecretString;
use photobackup::{Destination, FsRemote, Layout, Options, Outcome, Remote, RunEnd, State};
use photocore::sync::MutexExt;
use photocore::{tr, Library};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// Interval between two successful runs.
const EVERY: Duration = Duration::from_secs(15 * 60);
/// Reachability check of the destinations.
const TICK: Duration = Duration::from_secs(60);
/// Maximum wait after repeated errors.
const MAX_BACKOFF: Duration = Duration::from_secs(3600);
/// A destination that does not answer within this time (stuck network share)
/// counts as unreachable.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Wait before retrying a deferred request (another job running).
const RETRY_SOON: Duration = Duration::from_secs(5);
/// After this many days without a complete backup, warn; after the other
/// count, the warning becomes an alarm.
const WARN_DAYS: i64 = 7;
const ALARM_DAYS: i64 = 30;

#[derive(Default)]
struct Sched {
    /// Library the data below refers to.
    root: Option<PathBuf>,
    /// Runs requested by the user, with their confirmations.
    forced: HashMap<String, Options>,
    /// Run of all destinations as soon as possible (after an import).
    soon: bool,
    reachable: HashMap<String, bool>,
    last_try: HashMap<String, Instant>,
    /// Another installation writes to these destinations: confirmation needed.
    take_over: HashMap<String, i64>,
    /// Destinations with a reachability check still running (stuck past
    /// `PROBE_TIMEOUT`): another one is not started.
    probing: HashSet<String>,
    /// Run in progress.
    running: Option<Running>,
    /// Destinations being removed: no run starts on them.
    removing: HashSet<String>,
    /// Last text put in the menu (rewritten only if it changes).
    menu_text: String,
}

/// Run in progress: destination and progress.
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
        self.inner.lock_ok()
    }

    /// Run of all destinations as soon as possible (after an import or the
    /// maintenance on launch).
    pub fn soon(&self) {
        self.lock().soon = true;
        self.wake.notify_all();
    }

    fn force(&self, id: &str, opts: Options) {
        let mut s = self.lock();
        // Two requests for the same destination: confirmations add up.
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

/// Warning level about the backup's age.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Age {
    Ok,
    /// 7 days without a complete backup (or 1 if there has never been one).
    Warn,
    /// 30 days (since the last complete backup, or since the destination was
    /// added if there has never been one).
    Alarm,
}

/// Destination with the status the UI shows.
#[derive(Serialize)]
pub struct DestView {
    #[serde(flatten)]
    dest: Destination,
    /// `None` = not checked yet.
    reachable: Option<bool>,
    running: bool,
    /// Another installation on the same backup: date of its last run.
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

/// Network destination: the reachability check costs a request, and is done
/// only when a run is due.
fn is_network(d: &Destination) -> bool {
    d.kind == connect::S3
}

/// Progress for the UI ("backup-progress" event).
#[derive(Clone, Serialize)]
struct ProgressEvent {
    dest: String,
    phase: Phase,
    done: u64,
    total: u64,
    bytes: u64,
}

/// Wait before retrying a destination.
fn interval(d: &Destination) -> Duration {
    if d.failures <= 0 {
        return EVERY;
    }
    let exp = (d.failures - 1).clamp(0, 10) as u32;
    (TICK * 2u32.pow(exp)).min(MAX_BACKOFF)
}

/// Starts the scheduling thread (once, at app startup). If it does not
/// start, the app works anyway, without background backup.
pub fn start(app: &AppHandle) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("backup".into())
        .spawn(move || {
            let mut retry = false;
            loop {
                {
                    let state = app.state::<AppState>();
                    let s = state.backup.lock();
                    let pending = s.soon || !s.forced.is_empty();
                    // Short wait if there is a deferred request, none for a
                    // new request, one minute otherwise.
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
                // An unexpected error in a run does not stop backups
                // forever: it is logged and retried at the next check.
                retry = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tick(&app)))
                {
                    Ok(r) => r,
                    Err(p) => {
                        let msg = p
                            .downcast_ref::<&str>()
                            .map(|s| s.to_string())
                            .or_else(|| p.downcast_ref::<String>().cloned())
                            .unwrap_or_default();
                        log::error!("backup: unexpected error in run: {msg}");
                        let state = app.state::<AppState>();
                        state.backup.lock().running = None;
                        // At the next regular check, not right away: a
                        // recurring error must not loop.
                        false
                    }
                };
            }
        });
    if let Err(e) = spawned {
        log::error!("background backup not started: {e}");
    }
}

/// Does the destination answer within `PROBE_TIMEOUT`? The check runs in a
/// separate thread: a stuck network volume does not block the others.
fn probe(app: &AppHandle, d: &Destination, remote: &Arc<dyn Remote>) -> bool {
    let state = app.state::<AppState>();
    if !state.backup.lock().probing.insert(d.id.clone()) {
        // The previous check has not returned yet.
        return false;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let r = remote.clone();
    let id = d.id.clone();
    let app2 = app.clone();
    let spawned = std::thread::Builder::new()
        .name("backup-probe".into())
        .spawn(move || {
            // Even if the check fails unexpectedly, the destination does not
            // stay "probing" forever.
            // Only "unreachable" stops the run: another error (e.g. rejected
            // S3 credentials) lets it start, so the real error stays visible
            // on the destination. An unexpected check error (panic) counts as
            // unreachable.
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

/// One check of all destinations. True if a request was deferred (another
/// job running) and must be retried soon.
fn tick(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let usable = |l: &Arc<Library>| !l.is_closed() && !state.switching.load(Ordering::SeqCst);
    let lib = match state.lib_opt() {
        Some(l) if usable(&l) => l,
        _ => {
            // No usable library: the requests no longer apply.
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
    // No destination ever added: nothing to open or create.
    let st = if photobackup::state::state_path(&lib.root).exists() {
        match State::open(&lib.root) {
            Ok(s) => Some(s),
            Err(e) => {
                log::warn!("backup state cannot be opened: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let dests = match st.as_ref().map(|s| s.destinations()) {
        Some(Ok(d)) => d,
        Some(Err(e)) => {
            // The user's requests stay: retry at the next check. The UI shows
            // the error (`backup_destinations`).
            log::warn!("backup destinations: {e:#}");
            return false;
        }
        None if photobackup::state::state_path(&lib.root).exists() => return false,
        None => Vec::new(),
    };
    let (soon, forced) = {
        let mut s = state.backup.lock();
        // Requests for destinations that no longer exist: dropped.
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
            (
                s.reachable.get(&d.id).copied(),
                s.last_try.get(&d.id).copied(),
            )
        };
        let due_now =
            asked.is_some() || soon || last_try.is_none_or(|t| t.elapsed() >= interval(d));
        // Network: check only before a run (each check is a request to the
        // service); a disk also to notice when it comes back.
        if is_network(d) && !due_now {
            continue;
        }
        // Invalid configuration or missing secret: the error stays visible
        // on the destination instead of looking "pending", and is retried at
        // the next interval (not at every check: the keychain might ask for
        // permission each time).
        let failed_open = |e: anyhow::Error| {
            log::warn!("{}: {e:#}", d.name);
            state
                .backup
                .lock()
                .last_try
                .insert(d.id.clone(), Instant::now());
            if let Some(st) = st.as_ref() {
                let msg = photobackup::error_code(&e);
                let rec = st
                    .run_started(&d.id)
                    .and_then(|run| st.run_ended(run, &d.id, 0, 0, 0, None, RunEnd::Failed(&msg)));
                if let Err(e) = rec {
                    log::warn!("{}: error not recorded: {e:#}", d.name);
                }
            }
        };
        // The check needs only the destination (a folder does not read the
        // keychain); keys are read only before a run.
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
        let was = state
            .backup
            .lock()
            .reachable
            .insert(d.id.clone(), reachable);
        changed |= was != Some(reachable);
        if !reachable {
            // The UI shows "unreachable": the user's request does not stay
            // pending forever.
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
        match run_one(
            app,
            &lib,
            st,
            d,
            &layout,
            remote.as_ref(),
            asked.unwrap_or_default(),
        ) {
            Started::Yes => changed = true,
            Started::Gone => {}
            Started::Busy => {
                // Another job (or the library closing): retry.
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
    /// Not started: another job running or library closing.
    Busy,
    /// Not started: the destination was removed in the meantime.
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
    // Check again after registering the job: a library switch started in the
    // meantime has already cancelled and awaited the jobs, without seeing
    // this one.
    if lib.is_closed() || state.switching.load(Ordering::SeqCst) {
        return Started::Busy;
    }
    {
        let mut s = state.backup.lock();
        // Removal in progress: `backup_remove` checks `running` under the same
        // lock, so either it sees this run and stops it, or the run does not
        // start.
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
    // Removed entirely between reading the list and here.
    if !matches!(st.destination(&d.id), Ok(Some(_))) {
        state.backup.lock().running = None;
        return Started::Gone;
    }
    let _ = app.emit("backup-status", ());
    let cancel = job.cancel_flag();
    let mut throttle = photocore::sync::Throttle::new(Duration::from_millis(500));
    let res = photobackup::run_with(lib, st, d, layout, remote, opts, &cancel, &mut |p| {
        if let Some(r) = state.backup.lock().running.as_mut() {
            r.progress = p.clone();
        }
        if throttle.ready() {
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
                    "backup {}: {} originals, {} bytes, {} deleted{}",
                    d.name,
                    r.uploaded,
                    r.bytes,
                    r.deleted,
                    if r.quick { " (short run)" } else { "" }
                );
                if !r.damaged.is_empty() {
                    warning = Some(tr!(BackupDamaged, count = r.damaged.len()).to_string());
                }
            }
            Ok(Outcome::Cancelled(_)) => log::info!("backup {} interrupted", d.name),
            Ok(Outcome::NeedsTakeOver { updated_at }) => {
                s.take_over.insert(d.id.clone(), *updated_at);
            }
            Err(e) => log::warn!("backup {}: {e:#}", d.name),
        }
    }
    // Events outside the lock: whoever receives them can ask for the status.
    if let Some(w) = warning {
        let _ = app.emit("library-warning", w);
    }
    drop(job);
    let _ = app.emit("backup-status", ());
    Started::Yes
}

/// Status line for the Options menu.
fn status_line(dests: &[Destination]) -> String {
    let dests: Vec<&Destination> = dests.iter().filter(|d| d.enabled).collect();
    if dests.is_empty() {
        return tr!(BackupStatusOff).to_string();
    }
    // A destination never backed up: "never"; otherwise the oldest backup.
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

/// Adds a folder (external disk, NAS, cloud-synced folder) as a destination:
/// the backup goes into `<folder>/<Name>.photoapp`.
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
            if !st
                .destinations()?
                .iter()
                .any(|d| d.folder() == Some(dir.clone()))
            {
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

/// Removes the destination from the list; the backup stays where it is.
#[tauri::command]
pub async fn backup_remove(app: AppHandle, id: String) -> R<Vec<DestView>> {
    let state = app.state::<AppState>();
    let lib = state.lib()?;
    // If a run on this destination is in progress, stop it first. From the
    // same lock on, no new run starts on it (see `run_one`).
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
            // The run has not stopped yet: removing it now would leave the
            // run writing to a deleted destination.
            anyhow::bail!(tr!(LibraryBusy));
        }
        State::open(&lib.root)?.remove_destination(&id2)?;
        // The secrets are no longer needed (the backup stays where it is).
        for kind in [SecretKind::S3, SecretKind::Keys] {
            if let Err(e) = Keychain.delete(&id2, kind) {
                log::warn!("destination secret not removed from the keychain: {e:#}");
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

/// "Back up now": a run right away. With `id`, on that destination and with
/// the confirmations given by the user (take-over, backup to redo, held
/// deletions); without, on all active ones and with no confirmations. Error
/// if there are none.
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
                let dests: Vec<Destination> = if photobackup::state::state_path(&lib.root).exists()
                {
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

/// New destination in repository format (encrypted folder or S3), as the UI
/// sends it. Secrets arrive here and go only into the keychain: no command
/// returns them.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewRemote {
    /// `folder-encrypted` or `s3`.
    kind: String,
    /// Folder (encrypted folder).
    path: Option<String>,
    s3: Option<photobackup::s3::S3Config>,
    s3_secret: Option<String>,
    /// Encrypt (always for the encrypted folder; on S3 it is turned off only
    /// by explicit choice).
    encrypt: bool,
    /// Backup password: new, or to reconnect to an existing encrypted
    /// backup.
    password: Option<String>,
}

/// S3 destination given in a request: its settings (required), the client
/// and the secret key (empty if not given). The secret is taken by value so
/// that no plain copy outlives the `SecretString`.
fn s3_remote(
    cfg: Option<&photobackup::s3::S3Config>,
    secret: Option<String>,
) -> anyhow::Result<(
    &photobackup::s3::S3Config,
    photobackup::s3::S3Remote,
    SecretString,
)> {
    let cfg = cfg.ok_or_else(|| anyhow::anyhow!(tr!(BackupS3Missing)))?;
    let secret = SecretString::from(secret.unwrap_or_default());
    let remote = photobackup::s3::S3Remote::new(cfg, &secret)?;
    Ok((cfg, remote, secret))
}

/// File name accepted everywhere (Windows, GTK): an S3 destination name
/// contains `/`, a Windows disk name `E:\`.
fn portable_file_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if photocore::export::forbidden_name_char(c) {
                '-'
            } else {
                c
            }
        })
        .collect();
    let s = s
        .trim_matches(|c: char| c == '.' || c == ' ' || c == '-')
        .to_string();
    if s.is_empty() {
        "backup".into()
    } else {
        s
    }
}

/// Asks where to save the recovery key and writes it (Rust side only: the
/// UI never sees it). Without it, the destination is not created.
fn save_recovery_key(
    app: &AppHandle,
    id: &photobackup::age::x25519::Identity,
    name: &str,
) -> anyhow::Result<()> {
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
        // Only the user can read it (on Windows the permissions of the chosen
        // folder apply).
        opts.mode(0o600);
    }
    let mut f = opts.open(&path)?;
    // The mode applies only to a new file: an overwritten one keeps its
    // permissions, so they are set here too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(text.expose_secret().as_bytes())?;
    f.sync_all()?;
    drop(f);
    // Read back: a full disk or a cloud folder that refuses must not leave the
    // user without a key without knowing it.
    let back = std::fs::read_to_string(&path)?;
    anyhow::ensure!(back == *text.expose_secret(), tr!(BackupRecoveryNotSaved));
    Ok(())
}

/// Adds an encrypted folder or an S3 destination. If the destination already
/// has an encrypted backup of this library (new computer, reinstalled app),
/// it reconnects with its password; otherwise it must be empty.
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

fn add_remote(
    app: &AppHandle,
    lib: &Arc<Library>,
    req: NewRemote,
) -> anyhow::Result<Vec<DestView>> {
    let library_id = lib.reader().library_id()?;
    let st = State::open(&lib.root)?;
    let password = req
        .password
        .filter(|p| !p.is_empty())
        .map(SecretString::from);
    let (kind, name, mut config, remote, cloud, s3_secret): (
        &str,
        String,
        serde_json::Value,
        Arc<dyn Remote>,
        bool,
        Option<SecretString>,
    ) = match req.kind.as_str() {
        connect::FOLDER_ENCRYPTED => {
            let parent = PathBuf::from(req.path.unwrap_or_default());
            let dir = photobackup::location::repository_dir(&parent, &lib.root, &library_id)?;
            let parent = dir.parent().map(PathBuf::from).unwrap_or_default();
            if st
                .destinations()?
                .iter()
                .any(|d| d.folder() == Some(dir.clone()))
            {
                return views(app, lib);
            }
            let name = parent
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| parent.display().to_string());
            let cfg = photobackup::location::folder_config(&dir)?;
            let cloud = photobackup::cloud::looks_cloud_synced(&parent);
            (
                connect::FOLDER_ENCRYPTED,
                name,
                cfg,
                Arc::new(FsRemote::new(dir)),
                cloud,
                None,
            )
        }
        connect::S3 => {
            let (cfg, remote, secret) = s3_remote(req.s3.as_ref(), req.s3_secret)?;
            let same = |d: &Destination| {
                connect::s3_config(d).is_ok_and(|c| {
                    (
                        c.endpoint.trim(),
                        c.bucket.trim(),
                        c.prefix.trim_matches('/'),
                    ) == (
                        cfg.endpoint.trim(),
                        cfg.bucket.trim(),
                        cfg.prefix.trim_matches('/'),
                    )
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
            (
                connect::S3,
                name,
                serde_json::json!({ "s3": cfg }),
                Arc::new(remote),
                false,
                Some(secret),
            )
        }
        k => anyhow::bail!("unknown destination kind: {k}"),
    };
    // The encrypted folder always is.
    let encrypt = req.encrypt || kind == connect::FOLDER_ENCRYPTED;
    let setup = connect::prepare(remote.as_ref(), &library_id, encrypt, password.as_ref())?;
    // Encryption requested: never a destination without a key.
    if encrypt
        && matches!(
            setup,
            connect::Setup::New(None) | connect::Setup::Existing(None)
        )
    {
        return Err(photobackup::BackupError::NotEncrypted.into());
    }
    let (keys, new_repo) = match setup {
        connect::Setup::New(Some((keys, id, protected))) => {
            // The recovery key first of all: if the user cancels, nothing is
            // left, neither here nor on the destination.
            save_recovery_key(app, &id, &name)?;
            (Some(keys), Some(Some(protected)))
        }
        connect::Setup::New(None) => (None, Some(None)),
        connect::Setup::Existing(keys) => (keys, None),
    };
    anyhow::ensure!(
        kind != connect::FOLDER_ENCRYPTED || keys.is_some(),
        "encrypted folder without a key"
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
        // Nothing half-done: the destination and its secrets are removed.
        if let Err(e2) = st.remove_destination(&dest.id) {
            log::warn!("destination not removed after an error: {e2:#}");
        }
        for k in [SecretKind::S3, SecretKind::Keys] {
            if let Err(e2) = Keychain.delete(&dest.id, k) {
                log::warn!("secret not removed from the keychain after an error: {e2:#}");
            }
        }
        return Err(e);
    }
    views(app, lib)
}

/// Is the destination's S3 bucket protected from deletions (versioning or
/// Object Lock)? `None` if unknown (or not S3).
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

// --- Restore ---

/// Where to restore from: an already configured destination (secrets from
/// the keychain) or one given now (new computer, lost library). The recovery
/// key arrives as a file path: Rust reads it.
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

/// Backup opened and unlocked, waiting for the folder: in memory only, until
/// the restore succeeds or the procedure is closed.
struct PendingSlot {
    /// Grows at each opening and closing of the procedure: a restore puts the
    /// backup back only if nothing has changed in the meantime.
    generation: u64,
    open: Option<Pending>,
}

static PENDING: Mutex<PendingSlot> = Mutex::new(PendingSlot {
    generation: 0,
    open: None,
});

fn pending() -> std::sync::MutexGuard<'static, PendingSlot> {
    PENDING.lock_ok()
}

/// Destination to restore from and, if it is a configured destination, the
/// public key pinned locally (the backup must declare that one).
fn restore_remote(
    app: &AppHandle,
    req: &mut RestoreFrom,
) -> anyhow::Result<(Arc<dyn Remote>, Option<String>)> {
    if let Some(id) = &req.dest {
        let lib = app.state::<AppState>().lib().map_err(anyhow::Error::msg)?;
        let d = State::open(&lib.root)?
            .destination(id)?
            .ok_or_else(|| anyhow::anyhow!(tr!(BackupDestinationGone)))?;
        return Ok((connect::remote(&d, &Keychain)?, connect::recipient_of(&d)));
    }
    match req.kind.as_deref() {
        Some(connect::FOLDER_ENCRYPTED) => Ok((
            Arc::new(FsRemote::new(PathBuf::from(
                req.path.clone().unwrap_or_default(),
            ))),
            None,
        )),
        Some(connect::S3) => {
            // Taken, not cloned: only the SecretString keeps the key.
            let (_, remote, _) = s3_remote(req.s3.as_ref(), req.s3_secret.take())?;
            Ok((Arc::new(remote), None))
        }
        k => anyhow::bail!("unknown destination kind: {k:?}"),
    }
}

/// Opens and unlocks the backup; returns what it contains. The unlocked key
/// stays here (never sent to the UI) until the restore.
#[tauri::command]
pub async fn backup_restore_open(
    app: AppHandle,
    mut req: RestoreFrom,
) -> R<photobackup::restore::Summary> {
    use photobackup::restore::Credential;
    blocking(move || {
        let (remote, pinned) = restore_remote(&app, &mut req)?;
        let cred = match (
            req.recovery_file.filter(|p| !p.is_empty()),
            req.password.filter(|p| !p.is_empty()),
        ) {
            (Some(path), _) => {
                // The file saved at setup is small: a huge file is not a
                // recovery key.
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
        // New opening: a restore still running does not replace it.
        let mut p = pending();
        p.generation += 1;
        p.open = Some((remote, src));
        drop(p);
        Ok(summary)
    })
    .await
}

/// Restore outcome for the UI.
#[derive(Serialize)]
pub struct RestoreDone {
    path: String,
    report: photobackup::restore::Report,
}

/// Restores the backup opened with `backup_restore_open` into the chosen
/// folder: inside it, in `PhotoApp.photoapp` (or in the folder itself if it
/// is already a `.photoapp`, to resume an interrupted restore).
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
        let mut throttle = photocore::sync::Throttle::new(Duration::from_millis(250));
        let res =
            photobackup::restore::restore(remote.as_ref(), &src, &target, &cancel, &mut |p| {
                if throttle.ready() {
                    let _ = app.emit("restore-progress", p.clone());
                }
            });
        let finished = res
            .as_ref()
            .is_ok_and(|r| !r.cancelled && r.failed.is_empty());
        // Retry or resume is possible without re-entering the password, if
        // the procedure is still open.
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

/// Procedure closed: the unlocked key is forgotten, including that of a
/// restore still finishing.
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
        assert_eq!(
            age_level(&dest(0, Some(now - 31 * day), 0), now),
            Age::Alarm
        );
        // Never succeeded: warning after one day, alarm after 30.
        assert_eq!(age_level(&dest(0, None, now - 3600), now), Age::Ok);
        assert_eq!(age_level(&dest(0, None, now - 2 * day), now), Age::Warn);
        assert_eq!(age_level(&dest(0, None, now - 40 * day), now), Age::Alarm);
    }

    #[test]
    fn recovery_file_names_are_portable() {
        assert_eq!(portable_file_name("bucket/PhotoApp"), "bucket-PhotoApp");
        assert_eq!(portable_file_name("E:\\"), "E");
        assert_eq!(portable_file_name("Disk: photos?"), "Disk- photos");
        assert_eq!(portable_file_name("///"), "backup");
    }

    #[test]
    fn menu_status_shows_never_or_the_oldest_copy() {
        assert_eq!(status_line(&[]), tr!(BackupStatusOff).to_string());
        let never = [dest(0, Some(10), 0), dest(0, None, 0)];
        assert_eq!(status_line(&never), tr!(BackupStatusNever).to_string());
    }
}
