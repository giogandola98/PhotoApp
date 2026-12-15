//! A library is a self-contained folder (it can be moved to an external disk):
//!
//! ```text
//! Foto.photoapp/
//!   library.db          SQLite catalog
//!   originals/ab/<hash> originals (possibly losslessly compressed)
//!   cache/thumbs/…      thumbnails, regenerable
//!   cache/previews/…    large previews, regenerable
//!   edits/<id>/…        working copies and edit files of external editors
//!   backups/            copies of the catalog only (never originals or cache)
//!   logs/               import, verification and app logs
//!   library.lock        who has the library open (pid and computer)
//! ```

use crate::auto;
use crate::db::{AssetDetail, Db};
use crate::edits::{self, Adjustments};
use crate::faces::{self, FaceModels};
use crate::import::Progress;
use crate::meta::Kind;
use crate::store::{BlobStore, Codec, Damage};
use crate::thumbs;
use crate::tr;
use anyhow::{anyhow, Context, Result};
use image::RgbImage;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub struct Library {
    pub root: PathBuf,
    /// Read-only connections for UI requests.
    /// Declared before `db`, hence closed first: the last connection to
    /// close is the write one, which checkpoints the WAL into the catalog and
    /// removes `-wal` and `-shm` (a read-only one cannot do that).
    readers: Vec<Mutex<Db>>,
    /// The only write connection.
    db: Mutex<Db>,
    pub store: BlobStore,
    /// Import (shared) and permanent deletion (exclusive) do not overlap:
    /// an import that finds an original already present must not see it
    /// deleted by a purge before it has written the catalog.
    store_gate: RwLock<()>,
    /// Large previews created since the library was opened: every so often
    /// the size of their cache is checked.
    previews_made: AtomicUsize,
    /// Rows written by the write connection up to the last automatic backup
    /// (or to opening): if the counter has grown, the catalog has changed.
    changes_mark: AtomicU64,
    /// Face clustering state kept between one analysis and the next (with
    /// the people-change counter it is valid for): faces without a person are
    /// not all compared with each other again at every import.
    face_cluster: Mutex<Option<(u64, faces::Clusterer)>>,
    /// Faces deleted while an analysis holds the clustering outside
    /// `face_cluster` (`Some` for the whole analysis): the analysis removes
    /// them from its clustering at every batch and before putting it back in
    /// the cache. Always taken after `face_cluster`, never the other way
    /// round.
    face_forget_pending: Mutex<Option<Vec<crate::db::RemovedFace>>>,
    /// Library lock (one process at a time), shared between the openings in
    /// the same process. Declared after the connections: the instance stops
    /// counting among the live ones (see `LibraryLock::live`) only after
    /// closing all of them.
    lock: LiveLock,
    /// One catalog backup at a time (automatic, before an import, manual):
    /// two `VACUUM INTO` together double the work and the space.
    backup_gate: Mutex<()>,
    /// The library is about to be closed or its catalog replaced (restore of
    /// a backup): maintenance still running on this instance must no longer
    /// delete, clean up or back up.
    closed: AtomicBool,
    /// Catalog generation at opening (see `catalog_generation`): if it has
    /// been replaced in the meantime, nothing is written at closing.
    generation: u64,
    /// Instance let go (closing did not finish in time, another one was
    /// opened on the same folder in its place): at the end it does not close
    /// the session, which now belongs to the new one.
    abandoned: AtomicBool,
    /// Random value chosen at opening (see `catalog_mark`).
    session: u64,
}

/// End of a face analysis, however it goes: deleted faces no longer pile up
/// (a clustering not put back in the cache is rebuilt from the catalog).
struct PendingForgetGuard<'a>(&'a Library);

impl Drop for PendingForgetGuard<'_> {
    fn drop(&mut self) {
        *self.0.forget_pending() = None;
    }
}

/// File on disk with the original bytes; if temporary it is deleted on drop.
pub struct Materialized {
    pub path: PathBuf,
    _tmp: Option<tempfile::TempPath>,
}

/// Maximum size of the large preview cache (they are regenerated).
pub const PREVIEW_CACHE_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// Items deleted per batch when emptying the trash (see `empty_trash`).
const EMPTY_TRASH_BATCH: usize = 500;

/// After how many new previews the size of their cache is checked.
const PREVIEW_TRIM_EVERY: usize = 200;

/// Long side of the image the auto enhancement is computed on when the base
/// thumbnail is missing: enough for the statistics.
const AUTO_SIZE: u32 = 768;

/// Report of the auto enhancement of several items.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AutoReport {
    pub total: usize,
    pub done: usize,
    /// Videos (no adjustments) and items in the Trash.
    pub skipped: usize,
    pub failed: usize,
    /// The first errors (at most 100), with the file name.
    pub errors: Vec<String>,
    pub cancelled: bool,
}

/// External editor working copies untouched for this long are removed (they
/// are recreated from the original when needed; see
/// `Library::expire_edit_copies` for what stays).
pub const EDIT_COPY_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(14 * 86_400);

/// Temporary files older than this are leftovers of interrupted operations.
const STALE_TEMP_SECS: u64 = 3600;

/// Label of the backup made before restoring another one (name of files on
/// disk: must not change).
const BACKUP_BEFORE_RESTORE: &str = "before-restore";

/// How often the automatic catalog backup is made (if it has changed).
pub const AUTO_BACKUP_EVERY: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Keys in `meta`: the catalog changed after the last automatic backup
/// ("1"/"0"); a session is open ("1" at opening, "0" at closing: if it is
/// still "1" at opening, the app did not shut down cleanly).
const META_CHANGED: &str = "changed_since_auto_backup";
const META_SESSION: &str = "session_open";

/// Above this memory the face clustering state is not kept between one
/// analysis and the next (it is rebuilt from the catalog).
const FACE_CACHE_MAX_BYTES: usize = 200 * 1024 * 1024;

/// Keys in `meta` about failed automatic backups: the last error and how
/// many in a row. The age of the last successful one is read from the files
/// in the backup folder (see `newest_auto_backup_age`).
const META_AUTO_BACKUP_ERROR: &str = "auto_backup_error";
const META_AUTO_BACKUP_FAILURES: &str = "auto_backup_failures";

/// With no successful automatic backup for longer than this, and with failed
/// backups, the UI warns.
pub const AUTO_BACKUP_WARN_AFTER: std::time::Duration = std::time::Duration::from_secs(3 * 86_400);

/// Generations of the catalogs open in this process, per library folder:
/// restoring a backup advances it, so an old instance still alive knows the
/// file is no longer its own.
static CATALOG_GENERATIONS: Mutex<Vec<(PathBuf, u64)>> = Mutex::new(Vec::new());

fn catalog_key(root: &Path) -> PathBuf {
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}

/// Marker in the cache: thumbnails and face crops broken from 0.1.4 to 0.1.5
/// already removed. The name changes if what the cleanup removes changes.
const THUMB_FIX_MARKER: &str = "cache/.thumbs-huffman-fix-2";

/// Name of a derived thumbnail, to remove in the one-off cleanup:
/// `<hash>-<version>.jpg` (with adjustments) and, if `all`, also
/// `<hash>.jpg`. The filter is strict: nothing the app did not write.
fn is_thumb_derivative(name: &str, all: bool) -> bool {
    let Some(stem) = name.strip_suffix(".jpg") else {
        return false;
    };
    match stem.split_once('-') {
        Some((hash, ver)) => {
            crate::store::is_valid_hash(hash)
                && ver.len() == 10
                && ver.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }
        None => all && crate::store::is_valid_hash(stem),
    }
}

/// Removes, once only, what versions 0.1.4 to 0.1.5 derived by re-reading
/// thumbnails with the `image` decoder (green lines): thumbnails with
/// adjustments (`<hash>-<version>.jpg`), all small thumbnails (sometimes
/// derived from the normal one) and face crops. They are regenerated when
/// needed. Normal base thumbnails stay: their content is correct. Touches
/// only the cache, never originals or catalog, and does not follow symbolic
/// links.
fn drop_unreadable_thumb_derivatives(root: &Path) {
    let marker = root.join(THUMB_FIX_MARKER);
    if marker.exists() {
        return;
    }
    let mut ok = true;
    // Read errors: a missing folder is fine, the rest is not (retried at the
    // next opening instead of writing the marker).
    let mut read = |p: &Path| match std::fs::read_dir(p) {
        Ok(it) => it
            .filter_map(|e| e.map_err(|_| ok = false).ok())
            .collect::<Vec<_>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            log::warn!("thumbnail cache not read ({}): {e}", p.display());
            ok = false;
            Vec::new()
        }
    };
    let mut doomed = Vec::new();
    for (cache, all) in [("cache/thumbs", false), ("cache/thumbs-s", true)] {
        let dir = root.join(cache);
        // `symlink_metadata` and `DirEntry::file_type` do not follow links:
        // a folder linked elsewhere is not touched.
        if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        for sub in read(&dir) {
            if !sub.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            for e in read(&sub.path()) {
                let is_file = e.file_type().is_ok_and(|t| t.is_file());
                if is_file && is_thumb_derivative(&e.file_name().to_string_lossy(), all) {
                    doomed.push(e.path());
                }
            }
        }
    }
    let mut failed = 0usize;
    for p in doomed {
        if let Err(e) = std::fs::remove_file(&p) {
            if e.kind() != std::io::ErrorKind::NotFound {
                failed += 1;
            }
        }
    }
    if failed > 0 {
        log::warn!("{failed} thumbnails to regenerate not removed");
        ok = false;
    }
    match std::fs::remove_dir_all(root.join("cache/faces")) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            log::warn!("face crops not removed: {e}");
            ok = false;
        }
    }
    // If something was not removed, retry at the next opening.
    if ok {
        if let Err(e) = std::fs::write(&marker, b"") {
            log::warn!("thumbnail cleanup marker not written: {e}");
        }
    }
}

/// Current generation of the catalog of `root`.
fn catalog_generation(root: &Path) -> u64 {
    let key = catalog_key(root);
    let g = CATALOG_GENERATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.iter().find(|(k, _)| *k == key).map_or(0, |(_, v)| *v)
}

/// The catalog of `root` has been replaced.
fn bump_catalog_generation(root: &Path) {
    let key = catalog_key(root);
    let mut g = CATALOG_GENERATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match g.iter_mut().find(|(k, _)| *k == key) {
        Some((_, v)) => *v += 1,
        None => g.push((key, 1)),
    }
}

/// Cached thumbnail already available. If it exists but cannot be read (file
/// truncated by a crash, unexpected format) it is removed, so it is
/// regenerated instead of failing at every request: it is only cache.
fn open_cached_or_drop(p: &Path) -> Option<image::DynamicImage> {
    if !thumbs::usable(p) {
        return None;
    }
    match thumbs::open_cached(p) {
        Ok(img) => Some(img),
        Err(e) => {
            log::warn!("unreadable thumbnail {}, redoing it: {e:#}", p.display());
            let _ = std::fs::remove_file(p);
            None
        }
    }
}

impl Library {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(root.join("cache"))?;
        // The lock first of all: another process might be working on it.
        // From here the instance counts among the live ones (see
        // `LibraryLock::live`); if opening fails it stops counting when
        // `lock` is closed.
        let lock = LibraryLock::acquire(&root)?;
        // Files prepared for sharing (copies of the user's photos): removed
        // at the next opening of the library; every share also removes those
        // older than one hour (see the app's `share.rs`).
        match std::fs::remove_dir_all(root.join("cache").join("share")) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("share folder not emptied: {e}"),
        }
        // Generation read right away, before opening the catalog: a restore
        // that replaces it from here on advances it, and this instance will
        // know (see `is_closed`).
        let generation = catalog_generation(&root);
        let path = root.join("library.db");
        // A backup copy still without a catalog (first run not finished) is
        // not opened: it would become an empty library with scattered
        // originals.
        if root.join(BACKUP_MARKER).exists() && !path.exists() {
            anyhow::bail!("{}", tr!(BackupMirrorIncomplete));
        }
        // After the refusal above: a copy that is not opened stays as it is.
        drop_unreadable_thumb_derivatives(&root);
        let db = Db::open(&path).context(tr!(OpeningCatalog))?;
        detach_backup_mirror(&root, &db)?;
        // Before any other activity (no reader open yet): a catalog with a
        // lot of free space after large deletions is compacted.
        match db.vacuum_if_fragmented() {
            Ok(true) => log::info!("catalog compacted"),
            Ok(false) => {}
            Err(e) => log::warn!("catalog compaction failed: {e:#}"),
        }
        // Missed closing last time: the changes of that session were not
        // counted, the catalog is considered changed.
        if db.meta_get(META_SESSION)?.as_deref() == Some("1") {
            db.meta_set(META_CHANGED, "1")?;
        }
        db.meta_set(META_SESSION, "1")?;
        let changes_mark = AtomicU64::new(db.total_changes());
        let readers = (0..3)
            .map(|_| Db::open_reader(&path).map(Mutex::new))
            .collect::<Result<_>>()?;
        let store = BlobStore::new(root.join("originals"))?;
        Ok(Self {
            root,
            db: Mutex::new(db),
            readers,
            store,
            store_gate: RwLock::new(()),
            previews_made: AtomicUsize::new(0),
            changes_mark,
            face_cluster: Mutex::new(None),
            face_forget_pending: Mutex::new(None),
            lock,
            backup_gate: Mutex::new(()),
            closed: AtomicBool::new(false),
            generation,
            abandoned: AtomicBool::new(false),
            session: {
                // Random for every opening (see `catalog_mark`).
                use std::hash::{BuildHasher, Hasher};
                std::collections::hash_map::RandomState::new()
                    .build_hasher()
                    .finish()
            },
        })
    }

    /// Fingerprint of the catalog state: changes at every write made by this
    /// instance (and at every opening). Two equal values mean the catalog has
    /// not changed in the meantime; writes by other processes on the same
    /// library are not seen (there are none: see `lock`).
    pub fn catalog_mark(&self) -> String {
        format!("{:016x}:{}", self.session, self.db().total_changes())
    }

    /// Work to do after opening, to call in the background (opening stays
    /// fast, also at app startup): working copies moved from `cache/edit`
    /// (see `migrate_edit_dir`) and deleted originals left on disk (see
    /// `retry_pending_deletes`). Nothing if the library is already closing.
    /// Returns the deleted originals.
    pub fn after_open_maintenance(&self) -> usize {
        if self.is_closed() {
            return 0;
        }
        migrate_edit_dir(&self.root);
        if self.is_closed() {
            return 0;
        }
        let n = self.retry_pending_deletes();
        if n > 0 {
            log::info!("{n} deleted originals left on disk removed");
        }
        n
    }

    /// Lets this instance go (see `abandoned`): closes it, and at the end it
    /// no longer writes the session closing.
    pub fn abandon(&self) {
        self.abandoned.store(true, Ordering::SeqCst);
        self.close();
    }

    /// Folder of the working copies for external editors and their edit
    /// files (outside `cache/`, which stays fully regenerable).
    pub fn edits_dir(&self) -> PathBuf {
        self.root.join("edits")
    }

    /// Has the catalog changed after the last automatic backup?
    fn changed_since_auto_backup(&self) -> bool {
        let db = self.db();
        db.meta_get(META_CHANGED).ok().flatten().as_deref() != Some("0")
            || db.total_changes() > self.changes_mark.load(Ordering::SeqCst)
    }

    /// Age of the most recent automatic backup (`None` if there is none). A
    /// backup dated in the future (clock moved) does not count as recent.
    fn newest_auto_backup_age(&self) -> Option<std::time::Duration> {
        let dir = crate::db::backup_dir(&self.db_path());
        self.backups()
            .into_iter()
            .filter(|(n, _)| crate::db::is_auto_backup(n))
            .filter_map(|(n, _)| {
                std::fs::metadata(dir.join(n))
                    .and_then(|m| m.modified())
                    .ok()
            })
            .filter_map(|t| t.elapsed().ok())
            .min()
    }

    /// There is an automatic backup from the last 24 hours and the catalog
    /// has not changed since: the backup before a small import can be skipped
    /// (see `import::ImportGuard`).
    pub fn recent_auto_backup(&self) -> bool {
        self.newest_auto_backup_age()
            .is_some_and(|a| a < AUTO_BACKUP_EVERY)
            && !self.changed_since_auto_backup()
    }

    /// Copy of the catalog into the backup folder, one at a time (see
    /// `backup_gate`), on its own connection: the UI does not wait.
    pub fn backup_catalog(&self, label: &str) -> Result<PathBuf> {
        let _gate = self.backup_gate.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.db_path();
        Db::open_reader(&path)?.backup(&path, label)
    }

    /// Consistent copy of the catalog into `dest` (which must not exist), for
    /// the backup copy: `VACUUM INTO` from its own read-only connection, then
    /// an integrity check of the copy. A copy that fails it is removed and
    /// the run stops: never send a damaged catalog elsewhere. One at a time
    /// with the other backups (see `backup_gate`).
    pub fn snapshot_catalog(&self, dest: &Path) -> Result<()> {
        anyhow::ensure!(!dest.exists(), "{} already exists", dest.display());
        let _gate = self.backup_gate.lock().unwrap_or_else(|e| e.into_inner());
        let src = Db::open_reader(&self.db_path())?;
        if let Err(e) = src.vacuum_into(dest) {
            let _ = std::fs::remove_file(dest);
            return Err(e);
        }
        drop(src);
        if let Err(e) = crate::db::check_integrity(dest, true) {
            let _ = std::fs::remove_file(dest);
            return Err(e);
        }
        Ok(())
    }

    /// To hold while reading originals outside an import (backup copy): no
    /// permanent deletion removes them in the meantime.
    pub fn store_read_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.store_gate.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Automatic backup of the **catalog only** (`library.db`, copied with
    /// `VACUUM INTO`): never originals or cache, which stay where they are.
    /// Made if the last one is older than 24 hours (or there is none) and the
    /// catalog has changed since: a library nobody touches does not pile up
    /// copies. Skipped if another backup is running (e.g. the one before an
    /// import) or if the library is closing. 3 are kept
    /// (`AUTO_BACKUPS_KEPT`). The outcomes (error, how many failed in a row)
    /// stay in the catalog, for the warning in the UI (see
    /// `auto_backup_warning`). Returns the backup created.
    pub fn auto_backup_if_due(&self) -> Result<Option<PathBuf>> {
        if self.is_closed() {
            return Ok(None);
        }
        match self.newest_auto_backup_age() {
            Some(age) if age < AUTO_BACKUP_EVERY => return Ok(None),
            Some(_) if !self.changed_since_auto_backup() => return Ok(None),
            _ => {}
        }
        let Ok(_gate) = self.backup_gate.try_lock() else {
            return Ok(None);
        };
        let path = self.db_path();
        let before = self.db().total_changes();
        let made = match Db::open_reader(&path)
            .and_then(|db| db.backup(&path, crate::db::AUTO_BACKUP_LABEL))
        {
            Ok(p) => p,
            Err(e) => {
                self.note_auto_backup_failure(&e);
                return Err(e);
            }
        };
        // The "not changed" mark applies to what was there before the copy:
        // whatever was written in the meantime still counts as a change.
        let db = self.db();
        let pre = db.total_changes();
        db.meta_set(META_CHANGED, "0")?;
        db.meta_set(META_AUTO_BACKUP_FAILURES, "0")?;
        db.meta_set(META_AUTO_BACKUP_ERROR, "")?;
        let own = db.total_changes() - pre;
        self.changes_mark.store(before + own, Ordering::SeqCst);
        Ok(Some(made))
    }

    /// Records a failed automatic backup in the catalog.
    fn note_auto_backup_failure(&self, e: &anyhow::Error) {
        let db = self.db();
        let n: u64 = meta_number(&db, META_AUTO_BACKUP_FAILURES);
        let res = db
            .meta_set(META_AUTO_BACKUP_FAILURES, &(n + 1).to_string())
            .and_then(|_| db.meta_set(META_AUTO_BACKUP_ERROR, &format!("{e:#}")));
        if let Err(err) = res {
            log::warn!("automatic backup outcome not recorded: {err:#}");
        }
    }

    /// Warning for the UI: automatic backups are failing and there has been
    /// no successful one for longer than [`AUTO_BACKUP_WARN_AFTER`]. The
    /// message contains the last error.
    pub fn auto_backup_warning(&self) -> Option<String> {
        let db = self.reader();
        let failures: u64 = meta_number(&db, META_AUTO_BACKUP_FAILURES);
        if failures == 0 {
            return None;
        }
        let error = match db.meta_get(META_AUTO_BACKUP_ERROR) {
            Ok(v) => v.unwrap_or_default(),
            Err(e) => {
                log::warn!("last automatic backup error not read: {e:#}");
                String::new()
            }
        };
        drop(db);
        if self
            .newest_auto_backup_age()
            .is_some_and(|a| a <= AUTO_BACKUP_WARN_AFTER)
        {
            return None;
        }
        Some(tr!(AutoBackupFailing, count = failures, error = error))
    }

    /// Warning for the UI if the library's file system cannot lock files
    /// (some network disks): two computers might open it together.
    pub fn lock_warning(&self) -> Option<String> {
        self.lock.warning.clone()
    }

    /// Retries deleting removed originals whose file could not be deleted
    /// (Windows: file open in another program). Content the catalog knows
    /// (re-imported in the meantime, or a restored backup that still uses
    /// it) is never touched: only the request is forgotten. If the catalog
    /// does not answer, the request stays and so does the file. Returns the
    /// files removed.
    pub fn retry_pending_deletes(&self) -> usize {
        let pending = match self.db().pending_deletes() {
            Ok(p) => p,
            Err(e) => {
                log::warn!("deletions to retry not read: {e:#}");
                return 0;
            }
        };
        if pending.is_empty() {
            return 0;
        }
        let gate = self.store_exclusive();
        let mut n = 0;
        let mut left = 0;
        for hash in pending {
            let gone = match self.delete_blob_if_unreferenced(&gate, &hash) {
                Err(e) => {
                    log::warn!("original {hash}: catalog not readable, deletion postponed: {e:#}");
                    continue;
                }
                Ok(BlobDelete::Deleted) => {
                    n += 1;
                    true
                }
                // In use again (the file stays), already gone or invalid hash
                // (never a path): the request is forgotten.
                Ok(BlobDelete::Referenced | BlobDelete::Missing | BlobDelete::InvalidHash) => true,
                Ok(BlobDelete::Retry) => false,
            };
            if gone {
                if let Err(e) = self.db().remove_pending_delete(&hash) {
                    log::warn!("deletion to retry not removed: {e:#}");
                }
            } else {
                left += 1;
            }
        }
        if left > 0 {
            log::warn!("{left} removed originals still to delete: will retry");
        }
        n
    }

    /// Marks the library as closing (see `closed`). The connections to the
    /// catalog stay open as long as the instance lives: this is why a restore
    /// waits until none is left (see `restore_backup`).
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// The library is closing or its catalog has been replaced.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || catalog_generation(&self.root) != self.generation
    }

    /// Closes the session in the catalog (the changes of this session count
    /// for the next automatic backup; the session is recorded as cleanly
    /// closed). Must also be called at app exit, which may end the process
    /// without running `Drop`. "Catalog changed" is written first: if that
    /// fails, the session stays open, so the next opening considers it
    /// changed anyway. Nothing if the catalog was replaced by a restore.
    pub fn close_session(&self) {
        if catalog_generation(&self.root) != self.generation
            || self.abandoned.load(Ordering::SeqCst)
        {
            return;
        }
        // File system without locks: the lock file is emptied, so the next
        // opening does not warn about another instance that no longer exists.
        // Only if no other instance of this process is still alive (this one
        // counts until it is fully closed).
        if self.lock.live.load(Ordering::SeqCst) <= 1 {
            self.lock.clear_if_unlocked();
        }
        let db = self.db();
        if db.total_changes() > self.changes_mark.load(Ordering::SeqCst) {
            if let Err(e) = db.meta_set(META_CHANGED, "1") {
                log::warn!("catalog-changed mark not written, the session stays open: {e:#}");
                return;
            }
        }
        if let Err(e) = db.meta_set(META_SESSION, "0") {
            log::warn!("session closing not written: {e:#}");
        }
        // The mark just written does not count as a change.
        self.changes_mark
            .store(db.total_changes(), Ordering::SeqCst);
    }

    fn db_path(&self) -> PathBuf {
        self.root.join("library.db")
    }

    /// Available backups, most recent first: (file name, bytes).
    pub fn backups(&self) -> Vec<(String, u64)> {
        backups_in(&self.root)
    }

    /// Catalog backups of the library in `root`, without opening it (e.g. a
    /// catalog that no longer opens): (name, bytes), most recent first.
    pub fn backups_at(root: &Path) -> Vec<(String, u64)> {
        backups_in(root)
    }

    /// Shooting data: for items imported before catalog v2 they are read from
    /// the file the first time they are needed, then remembered.
    pub fn shot_info(&self, a: &AssetDetail) -> Result<crate::db::ShotInfo> {
        if a.exif_read || a.kind == "video" {
            return Ok(a.shot.clone());
        }
        let m = self.materialize(&a.hash, &a.ext)?;
        let meta = crate::meta::read(&m.path, Kind::parse(&a.kind));
        let s = crate::db::ShotInfo {
            iso: meta.iso,
            exposure: meta.exposure,
            fnumber: meta.fnumber,
            focal: meta.focal,
        };
        self.db().set_shot_info(a.id, &s)?;
        Ok(s)
    }

    /// To hold for the whole write of an import batch.
    pub(crate) fn import_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.store_gate.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Exclusive access to the originals store: no import batch is halfway
    /// (a file written or found again but not yet recorded in the catalog).
    /// Needed to delete originals (see
    /// [`delete_blob_if_unreferenced`](Self::delete_blob_if_unreferenced)).
    pub(crate) fn store_exclusive(&self) -> RwLockWriteGuard<'_, ()> {
        self.store_gate.write().unwrap_or_else(|e| e.into_inner())
    }

    /// The only place where a file is deleted from `originals/`. With the
    /// store held exclusively (`_gate`, see
    /// [`store_exclusive`](Self::store_exclusive)) and with the catalog write
    /// connection held the whole time, so nobody can record that content
    /// between the check and the deletion: the file is deleted only if at
    /// that moment no row of `blobs` has that hash and no item uses it as
    /// original or as edit. If the deletion fails (Windows: file open) it is
    /// recorded to retry it at the next opening (see
    /// [`retry_pending_deletes`](Self::retry_pending_deletes)). A catalog
    /// error leaves the file where it is.
    pub(crate) fn delete_blob_if_unreferenced(
        &self,
        _gate: &RwLockWriteGuard<'_, ()>,
        hash: &str,
    ) -> Result<BlobDelete> {
        // An invalid hash never becomes a path to delete.
        if !crate::store::is_valid_hash(hash) {
            log::warn!("invalid hash, no file deleted: {hash:?}");
            return Ok(BlobDelete::InvalidHash);
        }
        let db = self.db();
        if db.blob_referenced(hash)? {
            return Ok(BlobDelete::Referenced);
        }
        Ok(match std::fs::remove_file(self.store.path_for(hash)) {
            Ok(()) => BlobDelete::Deleted,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BlobDelete::Missing,
            Err(e) => {
                log::warn!("original {hash} not deleted, will retry: {e}");
                if let Err(e) = db.add_pending_delete(hash) {
                    log::warn!("deletion to retry not recorded: {e:#}");
                }
                BlobDelete::Retry
            }
        })
    }

    /// Counter to invalidate cached images in the UI.
    pub fn cache_gen(&self) -> Result<i64> {
        self.reader().cache_gen()
    }

    /// Puts a backup in place of the catalog. Must be called with the library
    /// closed: if in this process there is still a live `Library` instance
    /// on this folder, even one already closed with `close` or let go with
    /// `abandon`, the restore refuses (library busy). Its connections keep
    /// the catalog files open: on Windows they could be neither removed nor
    /// replaced. The current catalog is kept among the backups
    /// ("before-restore"; if it does not open, a raw copy of it
    /// "damaged" with WAL and index). A backup made by a newer version of
    /// PhotoApp, unreadable or not a catalog is refused before touching
    /// anything. The backup is prepared next to the catalog (with its WAL, if
    /// it has one; trash dates, deletions to retry, counters) and only at the
    /// end takes the place of `library.db`: an error before that point leaves
    /// the current catalog as it was.
    pub fn restore_backup(root: &Path, name: &str) -> Result<()> {
        let path = root.join("library.db");
        let dir = crate::db::backup_dir(&path);
        // Only a backup from the backup folder, by name: no paths and no
        // other files.
        if name.contains(['/', '\\']) || !name.starts_with("library-") || !name.ends_with(".db") {
            anyhow::bail!(tr!(InvalidBackup));
        }
        anyhow::ensure!(
            backups_in(root).iter().any(|(n, _)| n == name),
            tr!(BackupNotFound, name = name)
        );
        // Never under another process that has the library open (even on
        // another computer, library on a network disk), nor under an instance
        // still alive in this process.
        let _lock = LibraryLock::acquire_unshared(root)?;
        let src = dir.join(name);
        // The chosen backup is not deleted until the restore is finished:
        // the backups made below ("before-restore", "damaged")
        // prune their own family, which may be its family.
        let _protected = crate::db::ProtectedBackup::new(&src);

        // The backup must be a readable catalog, of a version this app can
        // open, before touching anything.
        {
            let b = Db::open_reader(&src)?;
            if b.schema_version()?
                .is_some_and(|v| v > crate::db::SCHEMA_VERSION)
            {
                return Err(crate::error::coded(
                    crate::error::ErrorKind::TooNew,
                    tr!(LibraryTooNew),
                ));
            }
            b.stats().context(tr!(BackupNotCatalog))?;
        }
        std::fs::create_dir_all(&dir)?;
        // Current catalog, WAL and index copied aside together, before any
        // opening touches them: when opening (and closing) a damaged catalog
        // SQLite may discard the WAL, and the latest changes may be only
        // there.
        let aside = AsideCopy::make(root, &dir)?;
        // The cache counter must not go back: UI images are cached by id, and
        // the backup's ids may point to other items.
        // The library identifier also stays the current one: a backup made
        // before 0.1.6 does not have one (it would get a new random one) and
        // the backup copies, tied to the current one, would refuse it as
        // another library.
        let (old_gen, old_id) = if path.exists() {
            match Db::open_reader(&path) {
                Ok(db) => (
                    db.cache_gen().unwrap_or_else(|e| {
                        log::warn!(
                            "restore: cache counter of the current catalog not read, starting from 0: {e:#}"
                        );
                        0
                    }),
                    db.library_id()
                        .inspect_err(|e| log::warn!("restore: current identifier not read: {e:#}"))
                        .ok(),
                ),
                Err(e) => {
                    log::warn!("restore: current catalog not read: {e:#}");
                    (0, None)
                }
            }
        } else {
            (0, None)
        };
        // Current catalog unreadable (often the reason for the restore): the
        // identifier from the most recent backup that has it.
        let old_id = old_id.or_else(|| {
            backups_in(root)
                .iter()
                .find_map(|(n, _)| Db::open_reader(&dir.join(n)).ok()?.library_id().ok())
        });
        if old_id.is_none() {
            log::warn!(
                "restore: library identifier not found, the backup's one stays: backup copies might not recognize it"
            );
        }
        // The backup, with its WAL and index if it has them (raw copy of a
        // damaged catalog), is prepared next to the catalog before making
        // other backups: from here on it no longer depends on the chosen
        // file.
        let tmp = root.join(RESTORE_TEMPS[0]);
        if let Err(e) = prepare_restored(&src, &tmp, old_gen, old_id.as_deref()) {
            remove_restore_temps(root);
            return Err(e);
        }
        // The current catalog goes among the backups. If it does not open or
        // cannot be copied (damaged), the raw copy made above is kept. If
        // instead there is no space for the backup, the restore stops: the
        // current catalog must not be replaced without setting it aside.
        if path.exists() {
            let saved = Db::open(&path).and_then(|db| {
                db.backup(&path, BACKUP_BEFORE_RESTORE)?;
                Ok(db)
            });
            match saved {
                Ok(db) => {
                    // The whole WAL into the main file before removing it:
                    // if later WAL and index are removed but the rename
                    // fails, the current catalog stays whole. Nobody else has
                    // the catalog open (exclusive lock), so it must succeed;
                    // otherwise stop here.
                    let done = db.checkpoint_truncate();
                    drop(db);
                    if let Err(e) = done.and_then(|()| ensure_wal_checkpointed(&path)) {
                        remove_restore_temps(root);
                        return Err(e.context(tr!(RestoreNotCompleted)));
                    }
                }
                Err(e) => {
                    if crate::error::kind_of(&e) == Some(crate::error::ErrorKind::NoSpace) {
                        remove_restore_temps(root);
                        return Err(e);
                    }
                    // Damaged catalog: its WAL (with the latest changes)
                    // stays in the raw copy, synced to disk before WAL and
                    // index are removed.
                    log::warn!("current catalog cannot be opened, a raw copy of it stays: {e:#}");
                    if let Err(e) = aside.keep_as_damaged(&dir) {
                        remove_restore_temps(root);
                        return Err(e);
                    }
                    crate::db::prune_backups(&dir);
                }
            }
        }
        install_restored(root, &tmp, &path)?;
        crate::store::sync_dir(root);
        // Face crops are per face id: those of the backup may point to other
        // faces. They are regenerated.
        if let Err(e) = std::fs::remove_dir_all(root.join("cache/faces")) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!("face crops not removed after the restore: {e}");
            }
        }
        Ok(())
    }

    pub fn db(&self) -> MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A free read-only connection (or the first one, waiting for it).
    pub fn reader(&self) -> MutexGuard<'_, Db> {
        for r in &self.readers {
            match r.try_lock() {
                Ok(g) => return g,
                Err(std::sync::TryLockError::Poisoned(e)) => return e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
        }
        self.readers[0].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Cache file for a hash: `<cache>/<first 2>/<hash>.jpg`. An invalid hash
    /// (tampered or damaged catalog) gives a fixed name inside the cache,
    /// never a path elsewhere.
    fn cache_file(&self, cache: &str, hash: &str) -> PathBuf {
        if !crate::store::is_valid_hash(hash) {
            return self.root.join(cache).join("__").join("invalid-hash.jpg");
        }
        self.root
            .join(cache)
            .join(&hash[..2])
            .join(format!("{hash}.jpg"))
    }

    pub fn thumb_path(&self, hash: &str) -> PathBuf {
        self.cache_file("cache/thumbs", hash)
    }

    /// Small thumbnail (long side `thumbs::SMALL_THUMB`): same name as the
    /// normal one, in another folder.
    pub fn small_thumb_path(&self, hash: &str) -> PathBuf {
        self.cache_file("cache/thumbs-s", hash)
    }

    pub fn preview_path(&self, hash: &str) -> PathBuf {
        self.cache_file("cache/previews", hash)
    }

    pub fn asset(&self, id: i64) -> Result<AssetDetail> {
        self.reader()
            .asset(id)?
            .ok_or_else(|| anyhow!(tr!(AssetNotFound, id = id)))
    }

    /// Codec an original is stored with (Raw if the catalog does not know it).
    pub fn codec_of(&self, hash: &str) -> Result<Codec> {
        Ok(self.reader().blob_codec(hash)?.unwrap_or(Codec::Raw))
    }

    /// Makes the original available as a file (no copy if not compressed).
    pub fn materialize(&self, hash: &str, ext: &str) -> Result<Materialized> {
        let codec = self.codec_of(hash)?;
        if codec == Codec::Raw {
            return Ok(Materialized {
                path: self.store.path_for(hash),
                _tmp: None,
            });
        }
        let data = self.store.read(hash, codec)?;
        // Extension from the catalog (it may be damaged or tampered with):
        // only letters and digits, never separators in the temp file name.
        let ext = crate::export::safe_ext(ext, "bin");
        let mut tmp = tempfile::Builder::new()
            .suffix(&format!(".{ext}"))
            .tempfile()?;
        std::io::Write::write_all(&mut tmp, &data)?;
        let tmp = tmp.into_temp_path();
        Ok(Materialized {
            path: tmp.to_path_buf(),
            _tmp: Some(tmp),
        })
    }

    /// Content to show: the edited version if present, with its kind and the
    /// orientation to apply (edits are already upright).
    fn display(a: &AssetDetail) -> (String, String, Kind, Option<u16>) {
        match (&a.edited_hash, &a.edited_ext) {
            // An edit of a video (Apple Photos render) is a video.
            (Some(h), Some(e)) => {
                let kind = if crate::meta::VIDEO_EXT.contains(&e.as_str()) {
                    Kind::Video
                } else {
                    Kind::Image
                };
                (h.clone(), e.clone(), kind, None)
            }
            _ => (
                a.hash.clone(),
                a.ext.clone(),
                Kind::parse(&a.kind),
                a.orientation,
            ),
        }
    }

    /// Content to play for a video: the edited version, if there is one and
    /// it is a video. (hash, extension).
    pub fn playback(&self, id: i64) -> Result<(String, String)> {
        let a = self.asset(id)?;
        let (hash, ext, kind, _) = Self::display(&a);
        Ok(if kind == Kind::Video {
            (hash, ext)
        } else {
            (a.hash, a.ext)
        })
    }

    /// Thumbnail paths of an item: the "base" ones (without adjustments, by
    /// hash) and the ones to show (with the adjustments, if any, with their
    /// version in the name).
    fn thumb_set(&self, a: &AssetDetail) -> ThumbSet {
        let (hash, ..) = Self::display(a);
        let base_big = self.thumb_path(&hash);
        let base_small = self.small_thumb_path(&hash);
        let adj = a
            .adjustments
            .as_deref()
            .and_then(|j| Adjustments::parse(j).map(|x| (edits::version(j), x)));
        let (big, small, adj) = match adj {
            Some((ver, adj)) => {
                let name = format!("{hash}-{ver}.jpg");
                (
                    base_big.with_file_name(&name),
                    base_small.with_file_name(&name),
                    Some(adj),
                )
            }
            None => (base_big.clone(), base_small.clone(), None),
        };
        ThumbSet {
            hash,
            base_big,
            base_small,
            big,
            small,
            adj,
        }
    }

    /// Small thumbnail (long side `thumbs::SMALL_THUMB`): for the small grid
    /// cells, 4 times fewer pixels.
    pub fn thumbnail_small(&self, id: i64) -> Result<PathBuf> {
        self.thumb_for(id, true)
    }

    /// Thumbnail path, generating it if missing. If the photo has
    /// adjustments, the thumbnail reflects them.
    pub fn thumbnail(&self, id: i64) -> Result<PathBuf> {
        self.thumb_for(id, false)
    }

    /// The two thumbnails (normal and small) are always created together, from
    /// the same image in memory.
    fn thumb_for(&self, id: i64, small: bool) -> Result<PathBuf> {
        let a = self.asset(id)?;
        let t = self.thumb_set(&a);
        let want = if small { &t.small } else { &t.big };
        if thumbs::usable(want) {
            return Ok(want.clone());
        }
        // Only the small one is missing (thumbnails made by earlier
        // versions): derive it from the normal one.
        if small {
            if let Some(big) = open_cached_or_drop(&t.big) {
                thumbs::save_small(&big, &t.small)?;
                return Ok(t.small);
            }
        }
        let base = if let Some(base) = open_cached_or_drop(&t.base_big) {
            base
        } else {
            // A file that cannot be decoded (broken video, format without
            // ffmpeg) must not be retried at every scroll: each attempt may
            // keep a thread busy until the tool's timeout.
            if thumbs::recently_failed(&t.base_big) {
                anyhow::bail!(tr!(ThumbUnavailable));
            }
            let img = self
                .render_display(&a, thumbs::THUMB_SIZE)
                .inspect_err(|_| thumbs::mark_failed(&t.base_big))?;
            thumbs::save_thumb_pair(&img, &t.base_big, &t.base_small)?;
            img
        };
        match &t.adj {
            None => {
                if !thumbs::usable(&t.base_small) {
                    thumbs::save_small(&base, &t.base_small)?;
                }
            }
            Some(adj) => self.write_adjusted_thumbs(&t, &base, adj)?,
        }
        Ok(want.clone())
    }

    /// Thumbnails with the adjustments (from the base thumbnail already in
    /// memory), deleting those of earlier versions of the adjustments.
    fn write_adjusted_thumbs(
        &self,
        t: &ThumbSet,
        base: &image::DynamicImage,
        adj: &Adjustments,
    ) -> Result<()> {
        let out = image::DynamicImage::ImageRgb8(edits::apply(base, adj));
        thumbs::save_thumb_pair(&out, &t.big, &t.small)?;
        self.remove_adjusted_thumbs(&t.hash, &[&t.big, &t.small]);
        Ok(())
    }

    /// Deletes the thumbnails with adjustments (`<hash>-<version>.jpg`) of a
    /// content, except those in `keep`.
    fn remove_adjusted_thumbs(&self, hash: &str, keep: &[&PathBuf]) {
        let prefix = format!("{hash}-");
        for dir in [self.thumb_path(hash), self.small_thumb_path(hash)]
            .iter()
            .filter_map(|p| p.parent())
        {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let n = e.file_name();
                let n = n.to_string_lossy();
                if n.starts_with(&prefix) && n.ends_with(".jpg") && !keep.contains(&&e.path()) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    /// Automatic adjustments ("magic wand") for an item, computed on the same
    /// image the editor starts from, in the part that remains with the
    /// geometry `geometry` (rotation, straightening, crop; light and color in
    /// it do not matter). Saves nothing.
    pub fn auto_adjust(&self, id: i64, geometry: Option<&Adjustments>) -> Result<auto::Auto> {
        let a = self.asset(id)?;
        if Self::display(&a).2 == Kind::Video {
            anyhow::bail!(tr!(AutoNotForVideo));
        }
        self.auto_for(&a, geometry)
    }

    fn auto_for(&self, a: &AssetDetail, geometry: Option<&Adjustments>) -> Result<auto::Auto> {
        // The base thumbnail (without adjustments) is enough for the
        // statistics and avoids decoding HEIC and RAW again; if missing, the
        // editor image scaled down.
        let img = match open_cached_or_drop(&self.thumb_set(a).base_big) {
            Some(img) => img,
            None => self.render_display(a, AUTO_SIZE)?,
        };
        let visible = match geometry {
            Some(g) => edits::apply(&img, &auto::geometry_only(g)),
            None => img.to_rgb8(),
        };
        // Nothing to measure (empty image or crop): an error, never zeros
        // that would wipe the saved light and color.
        auto::auto(&visible).ok_or_else(|| anyhow!(tr!(AutoNotMeasurable)))
    }

    /// Auto enhancement of several items: for each one, light and color are
    /// computed from the visible part of its photo and replace the saved
    /// ones; crop, rotation and the rest stay. Videos and items in the trash
    /// are skipped; unreadable saved adjustments are not overwritten. Each
    /// item is saved on its own, and only if nobody changed its adjustments in
    /// the meantime (e.g. a crop saved from the editor): in that case it is
    /// redone with the new ones, at most three times, then reported as failed.
    pub fn auto_adjust_many(
        &self,
        ids: &[i64],
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(usize, usize),
    ) -> Result<AutoReport> {
        let mut seen = std::collections::HashSet::new();
        let ids: Vec<i64> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        let total = ids.len();
        let mut rep = AutoReport {
            total,
            ..Default::default()
        };
        for (i, &id) in ids.iter().enumerate() {
            // Also when the library is closed (exit): no writes after that.
            if cancel.load(Ordering::SeqCst) || self.is_closed() {
                rep.cancelled = true;
                break;
            }
            on_progress(i, total);
            match self.auto_one(id) {
                Ok(true) => rep.done += 1,
                Ok(false) => rep.skipped += 1,
                Err(e) => {
                    rep.failed += 1;
                    log::warn!("auto enhancement of {id}: {e:#}");
                    if rep.errors.len() < 100 {
                        let name = self
                            .asset(id)
                            .map(|a| a.filename)
                            .unwrap_or_else(|_| id.to_string());
                        // Only the main message: the chain may contain internal paths.
                        rep.errors.push(format!("{name}: {e}"));
                    }
                }
            }
        }
        on_progress(rep.done + rep.skipped + rep.failed, total);
        Ok(rep)
    }

    /// One item of `auto_adjust_many`: true if enhanced, false if skipped.
    fn auto_one(&self, id: i64) -> Result<bool> {
        self.auto_one_with(id, &mut |_| {})
    }

    /// `auto_one` with a hook called after the computation and before the
    /// write (attempt number), so tests can change the adjustments meanwhile.
    fn auto_one_with(&self, id: i64, before_write: &mut dyn FnMut(usize)) -> Result<bool> {
        // Adjustments changed during the computation: redo, at most three
        // times, also re-reading the item (its base image may change); then
        // the item is reported as failed.
        for attempt in 0..3 {
            let a = self.asset(id)?;
            if Self::display(&a).2 == Kind::Video {
                return Ok(false);
            }
            let Some(crate::db::AdjState {
                json: saved,
                ver,
                trashed,
            }) = self.reader().adjustments_state(id)?
            else {
                anyhow::bail!(tr!(AssetNotFound));
            };
            if trashed {
                return Ok(false);
            }
            let geometry = match saved.as_deref() {
                None => None,
                Some(j) => {
                    Some(Adjustments::parse(j).ok_or_else(|| anyhow!(tr!(AdjustmentsUnreadable)))?)
                }
            };
            let found = self.auto_for(&a, geometry.as_ref())?;
            let json = found
                .merge_into(saved.as_deref())
                .ok_or_else(|| anyhow!(tr!(AdjustmentsUnreadable)))?;
            before_write(attempt);
            if self.db().set_adjustments_if(id, &json, ver)? {
                return Ok(true);
            }
        }
        anyhow::bail!(tr!(AdjustmentsBusy))
    }

    /// Saves (or removes, with `None`) the adjustments of an item. Removing
    /// them also deletes the thumbnails that reflected them.
    pub fn set_adjustments(&self, id: i64, json: Option<&str>) -> Result<()> {
        self.db().set_adjustments(id, json)?;
        if json.is_none() {
            let a = self.asset(id)?;
            let (hash, ..) = Self::display(&a);
            self.remove_adjusted_thumbs(&hash, &[]);
        }
        Ok(())
    }

    /// Image to show (edited version if any) scaled down to side `max`.
    fn render_display(&self, a: &AssetDetail, max: u32) -> Result<image::DynamicImage> {
        let (hash, ext, kind, orientation) = Self::display(a);
        let m = self.materialize(&hash, &ext)?;
        thumbs::render(&m.path, kind, &ext, orientation, max)
    }

    /// Full-resolution image to use as the base for exporting edits (RAWs are
    /// developed from the original file).
    pub(crate) fn full_image(&self, a: &AssetDetail) -> Result<image::DynamicImage> {
        let (hash, ext, kind, orientation) = Self::display(a);
        self.decode_full(&hash, &ext, kind, orientation)
    }

    /// Like [`Self::full_image`], but always the original: the Apple Photos
    /// render, if any, is ignored.
    pub(crate) fn original_image(&self, a: &AssetDetail) -> Result<image::DynamicImage> {
        self.decode_full(&a.hash, &a.ext, Kind::parse(&a.kind), a.orientation)
    }

    fn decode_full(
        &self,
        hash: &str,
        ext: &str,
        kind: Kind,
        orientation: Option<u16>,
    ) -> Result<image::DynamicImage> {
        let m = self.materialize(hash, ext)?;
        if kind == Kind::Raw {
            if let Ok(mut img) = thumbs::develop_raw(&m.path) {
                img.apply_orientation(thumbs::orientation_from_exif(orientation));
                return Ok(img);
            }
        }
        thumbs::render(&m.path, kind, ext, orientation, u32::MAX)
    }

    /// Large preview for the viewer. `None` if the webview can show the
    /// original directly (JPEG/PNG/WebP/GIF, video).
    pub fn preview(&self, id: i64) -> Result<Option<PathBuf>> {
        let a = self.asset(id)?;
        let (hash, ext, kind, orientation) = Self::display(&a);
        if kind == Kind::Video || thumbs::browser_native(&ext) {
            return Ok(None);
        }
        let dest = self.preview_path(&hash);
        if thumbs::usable(&dest) {
            return Ok(Some(dest));
        }
        let m = self.materialize(&hash, &ext)?;
        let img = thumbs::render(&m.path, kind, &ext, orientation, thumbs::PREVIEW_SIZE)?;
        thumbs::save_jpeg(&img, &dest, thumbs::PREVIEW_QUALITY)?;
        self.preview_made();
        Ok(Some(dest))
    }

    /// Counts a new preview and every so often brings the cache within the
    /// limit.
    fn preview_made(&self) {
        if (self.previews_made.fetch_add(1, Ordering::Relaxed) + 1)
            .is_multiple_of(PREVIEW_TRIM_EVERY)
        {
            self.trim_previews(PREVIEW_CACHE_MAX);
        }
    }

    /// Bytes to show in the viewer when the format is native.
    pub fn display_bytes(&self, id: i64) -> Result<(Vec<u8>, String)> {
        let a = self.asset(id)?;
        let (hash, ext, _, _) = Self::display(&a);
        Ok((self.store.read(&hash, self.codec_of(&hash)?)?, ext))
    }

    /// Writes the original of an item to a new file, bit-for-bit identical
    /// (verified against the catalog hash). Never overwrites: if the file
    /// already exists it is an error.
    pub(crate) fn export_blob(&self, a: &AssetDetail, target: &Path) -> Result<()> {
        self.export_content(&a.hash, Codec::parse(&a.codec)?, &a.filename, target)
    }

    /// Like `export_blob`, for any content of the catalog (e.g. the edited
    /// version of an item); `name` for the messages.
    pub(crate) fn export_hash(&self, hash: &str, name: &str, target: &Path) -> Result<()> {
        self.export_content(hash, self.codec_of(hash)?, name, target)
    }

    fn export_content(&self, hash: &str, codec: Codec, name: &str, target: &Path) -> Result<()> {
        let mut f = std::io::BufWriter::new(
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)?,
        );
        let res = self
            .store
            .copy_to(hash, codec, &mut f)
            .and_then(|h| Ok(std::io::Write::flush(&mut f).map(|_| h)?));
        match res {
            Ok(h) if h == hash => Ok(()),
            other => {
                drop(f);
                let _ = std::fs::remove_file(target);
                match other {
                    Err(e) => Err(e),
                    _ => Err(anyhow!(tr!(ExportMismatch, name = name))),
                }
            }
        }
    }

    /// Deletes permanently: catalog, originals no longer used, thumbnails,
    /// previews and face crops. Returns (items deleted, bytes freed on
    /// disk).
    pub fn purge(&self, ids: &[i64]) -> Result<(usize, u64)> {
        if ids.is_empty() {
            return Ok((0, 0));
        }
        if self.is_closed() {
            anyhow::bail!(tr!(LibraryBusy));
        }
        let gate = self.store_exclusive();
        let purged = {
            let db = self.db();
            let purged = db.purge(ids)?;
            if purged.ids.is_empty() {
                return Ok((0, 0));
            }
            db.bump_cache_gen(0)?;
            // First the catalog, durable on disk, then the files: an
            // interruption (even a power cut) leaves at most orphan files, never
            // catalog entries without an original.
            db.make_durable(&self.db_path())?;
            purged
        };
        // Working copies for external editors (by id).
        for id in &purged.ids {
            let dir = self.edits_dir().join(id.to_string());
            match std::fs::remove_dir_all(&dir) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    log::warn!("{}: working copy not deleted: {e}", dir.display())
                }
                _ => {}
            }
        }
        self.forget_faces(&purged.faces);
        let mut bytes = 0;
        for (hash, size) in &purged.freed {
            // Invalid hash: no file (see `delete_blob_if_unreferenced`).
            if !crate::store::is_valid_hash(hash) {
                log::warn!("invalid hash in the catalog, no file deleted: {hash:?}");
                continue;
            }
            // Central re-check: the file is deleted only if nobody uses it
            // any more. On Windows an open file (antivirus, preview) cannot be
            // deleted: it stays recorded and is retried at the next opening,
            // so no orphans are left.
            match self.delete_blob_if_unreferenced(&gate, hash) {
                Ok(BlobDelete::Deleted) => bytes += size,
                Ok(_) => {}
                Err(e) => {
                    log::warn!("original {hash}: catalog not readable, file kept: {e:#}")
                }
            }
            let _ = std::fs::remove_file(self.preview_path(hash));
        }
        // Thumbnails (normal and small, with the adjustment versions and the
        // error markers): a single read per folder, not one per hash.
        let mut by_dir: std::collections::HashMap<&str, std::collections::HashSet<&str>> =
            std::collections::HashMap::new();
        for (hash, _) in purged
            .freed
            .iter()
            .filter(|(h, _)| crate::store::is_valid_hash(h))
        {
            by_dir.entry(&hash[..2]).or_default().insert(hash.as_str());
        }
        for (prefix, hashes) in by_dir {
            for cache in ["cache/thumbs", "cache/thumbs-s"] {
                for e in std::fs::read_dir(self.root.join(cache).join(prefix))
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    let n = e.file_name();
                    let n = n.to_string_lossy();
                    // Names: "<hash>.jpg", "<hash>-<version>.jpg", "<hash>-failed".
                    let stem = n.split(['.', '-']).next().unwrap_or("");
                    if hashes.contains(&stem) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
        Ok((purged.ids.len(), bytes))
    }

    /// Empties the trash: everything, or only the items deleted more than
    /// `older_than_secs` seconds ago (automatic cleanup).
    /// In batches: if the library closes in the meantime (restore, library
    /// switch) it stops between one batch and the next.
    pub fn empty_trash(&self, older_than_secs: Option<i64>) -> Result<(usize, u64)> {
        if self.is_closed() {
            return Ok((0, 0));
        }
        let before = older_than_secs.map(|s| chrono::Utc::now().timestamp() - s);
        let ids = self.reader().trashed_ids(before)?;
        let (mut n, mut bytes) = (0, 0);
        for chunk in ids.chunks(EMPTY_TRASH_BATCH) {
            if self.is_closed() {
                break;
            }
            let (a, b) = self.purge(chunk)?;
            n += a;
            bytes += b;
        }
        Ok((n, bytes))
    }

    /// Originals on disk the catalog no longer knows (e.g. after restoring a
    /// backup or an interrupted import). Excludes those written in the last
    /// 10 minutes, which might belong to an import still running.
    pub fn orphans(&self) -> Result<Vec<(String, u64)>> {
        let known: std::collections::HashSet<String> =
            self.reader().blobs()?.into_iter().map(|(h, _)| h).collect();
        Ok(self
            .store
            .list()
            .into_iter()
            .filter(|(h, _)| !known.contains(h))
            .filter_map(|(h, p)| {
                let md = std::fs::metadata(&p).ok()?;
                let recent = md
                    .modified()
                    .ok()?
                    .elapsed()
                    .map(|a| a.as_secs() < 600)
                    .unwrap_or(true);
                (!recent).then_some((h, md.len()))
            })
            .collect())
    }

    /// Brings orphan originals back into the library as new items (dates and
    /// location are re-read from the files). Returns the import outcome,
    /// which is protected like the others (backup and verification). Orphans
    /// of an unrecognized type stay where they are and are counted among the
    /// errors (`unrecognized`).
    pub fn recover_orphans(
        &self,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(&Progress),
    ) -> Result<Progress> {
        let dir = tempfile::tempdir_in(self.root.join("cache"))?;
        let mut seed = Progress::default();
        for (hash, _) in self.orphans()? {
            if cancel.load(Ordering::Relaxed) {
                let p = Progress {
                    cancelled: true,
                    phase: tr!(PhaseDone).into(),
                    ..Default::default()
                };
                on_progress(&p);
                return Ok(p);
            }
            let short = hash.get(..12).unwrap_or(&hash);
            match self.materialize_orphan(&hash, dir.path()) {
                Ok(true) => {}
                Ok(false) => {
                    seed.unrecognized += 1;
                    seed.fail(tr!(OrphanUnrecognized, name = short));
                }
                Err(e) => seed.fail(format!("{short}: {e:#}")),
            }
        }
        seed.total = seed.failed;
        seed.done = seed.failed;
        // Orphans are already on disk (adopted in place or linked): no space
        // check, which would count them in full.
        let opts = crate::import::ImportOptions {
            skip_space_check: true,
        };
        crate::import::import_folder_as(
            self,
            dir.path(),
            &dir.path().display().to_string(),
            seed,
            opts,
            cancel,
            on_progress,
        )
    }

    /// Copies an orphan into `dir` with a recognizable name and extension.
    /// False if the file type is not recognized.
    fn materialize_orphan(&self, hash: &str, dir: &Path) -> Result<bool> {
        use std::io::{Read, Write};
        let src = self.store.path_for(hash);
        // The content might no longer match the name (damaged file): in that
        // case what is there is recovered, as it is.
        let codec = self.store.identify(hash).unwrap_or(Codec::Raw);
        let head = |p: &Path| -> Result<Vec<u8>> {
            let mut head = vec![0u8; 8192];
            let n = std::fs::File::open(p)?.read(&mut head)?;
            head.truncate(n);
            Ok(head)
        };
        let named = |ext: &str| {
            dir.join(format!(
                "{}-{}.{ext}",
                tr!(RecoveredPrefix),
                hash.get(..12).unwrap_or(hash)
            ))
        };
        if codec == Codec::Raw {
            let Some(ext) = sniff_ext(&head(&src)?) else {
                return Ok(false);
            };
            // A link (same volume: `dir` is in the library) takes no space and
            // leaves the original in place; the import only reads it and finds
            // the content already in the store. Where links do not exist
            // (FAT/exFAT) a copy (on APFS a clone).
            let dest = named(ext);
            if std::fs::hard_link(&src, &dest).is_err() {
                std::fs::copy(&src, &dest)?;
            }
            return Ok(true);
        }
        // Compressed: streaming decode to a file, never all in memory.
        let tmp = dir.join(format!(".{hash}"));
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            self.store.copy_to(hash, codec, &mut w)?;
            w.flush()?;
        }
        match sniff_ext(&head(&tmp)?) {
            Some(ext) => std::fs::rename(&tmp, named(ext))?,
            None => {
                std::fs::remove_file(&tmp)?;
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Deletes orphan originals and leftover temporary files.
    /// Returns (files deleted, bytes freed).
    pub fn delete_orphans(&self) -> Result<(usize, u64)> {
        let gate = self.store_exclusive();
        let mut n = 0;
        let mut bytes = 0;
        for (hash, size) in self.orphans()? {
            // Central re-check under the lock: it might have been re-imported
            // in the meantime.
            if self.delete_blob_if_unreferenced(&gate, &hash)? == BlobDelete::Deleted {
                n += 1;
                bytes += size;
            }
        }
        let (tn, tb) = remove_all(self.store.stale_temps(), &|| false);
        Ok((n + tn, bytes + tb))
    }

    /// Re-reads all originals: those that no longer match their hash are
    /// corrupt, those that cannot be read (disk error, missing file, disk
    /// disconnected) are unreadable: two different things. Both are flagged
    /// in the catalog (with the kind), so the next import from the source
    /// re-checks and repairs them; intact ones lose the flag. The log
    /// (`logs/verify-…`) is written before touching the catalog; if the
    /// catalog then fails to update, the report is returned anyway with
    /// `mark_error`. Originals that left the catalog during the verification
    /// (deleted, import cancelled) do not count. `cancel` interrupts (what was
    /// found is returned); `on_progress(done, total)`.
    pub fn verify_originals(
        &self,
        cancel: &AtomicBool,
        on_progress: &(dyn Fn(usize, usize) + Sync),
    ) -> Result<VerifyReport> {
        use rayon::prelude::*;
        let blobs = self.reader().blobs()?;
        let total = blobs.len();
        let count = AtomicUsize::new(0);
        on_progress(0, total);
        let results: Vec<(String, BlobCheck)> = blobs
            .par_iter()
            .filter_map(|(h, c)| {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                // Unknown codec (catalog from a newer version or damaged): it
                // cannot be read, which says nothing about the content.
                let r = match Codec::parse(c) {
                    Ok(c) => check_blob(&self.store, h, c),
                    Err(e) => BlobCheck::Unreadable(format!("{e:#}")),
                };
                on_progress(count.fetch_add(1, Ordering::Relaxed) + 1, total);
                Some((h.clone(), r))
            })
            .collect();
        // Interrupted only if something was left to check.
        let mut rep = VerifyReport {
            cancelled: results.len() < total,
            ..Default::default()
        };
        let mut ok = Vec::new();
        for (h, r) in results {
            rep.checked += 1;
            match r {
                BlobCheck::Ok => ok.push(h),
                BlobCheck::Corrupt => rep.corrupt.push(h),
                BlobCheck::Unreadable(msg) => rep.unreadable.push((h, msg)),
            }
        }
        rep.corrupt.sort();
        rep.unreadable.sort();
        let flagged: Vec<(String, Damage)> = rep
            .corrupt
            .iter()
            .map(|h| (h.clone(), Damage::Corrupt))
            .chain(
                rep.unreadable
                    .iter()
                    .map(|(h, _)| (h.clone(), Damage::Unreadable)),
            )
            .collect();
        // The log first: even if the catalog does not answer, the full report
        // stays on disk.
        match self.write_verify_log(&rep) {
            Ok(p) => rep.log_file = Some(p),
            Err(e) => {
                log::warn!("verification log not written: {e:#}");
                rep.log_error = Some(format!("{e:#}"));
            }
        }
        match self
            .db()
            .record_verify(&flagged, &ok, chrono::Utc::now().timestamp())
        {
            Ok(vanished) if !vanished.is_empty() => {
                let gone: std::collections::HashSet<String> = vanished.into_iter().collect();
                rep.corrupt.retain(|h| !gone.contains(h));
                rep.unreadable.retain(|(h, _)| !gone.contains(h));
                rep.checked -= gone.len().min(rep.checked);
            }
            Ok(_) => {}
            Err(e) => {
                log::warn!("verification outcome not recorded in the catalog: {e:#}");
                rep.mark_error = Some(format!("{e:#}"));
            }
        }
        Ok(rep)
    }

    /// Writes the full log of a verification to
    /// `logs/verify-YYYYMMDD-HHMMSS.txt` (the last 50 are kept).
    pub fn write_verify_log(&self, rep: &VerifyReport) -> Result<PathBuf> {
        let dir = self.root.join("logs");
        crate::logging::create_private_dir(&dir)?;
        let now = chrono::Local::now();
        let path = dir.join(format!("verify-{}.txt", now.format("%Y%m%d-%H%M%S")));
        let mut text = tr!(
            VerifyLogHeader,
            version = env!("CARGO_PKG_VERSION"),
            date = now.format(tr!(LogDateFormat)),
            checked = rep.checked,
            corrupt = rep.corrupt.len(),
            unreadable = rep.unreadable.len(),
        );
        if rep.cancelled {
            text.push_str(tr!(VerifyLogStopped));
            text.push('\n');
        }
        let db = self.reader();
        if !rep.corrupt.is_empty() {
            text.push_str(&format!("\n{}\n", tr!(VerifyLogCorrupt)));
            // One line per file: names, hashes and messages without newlines
            // or characters that disguise the text (see `escape_controls`).
            let esc = crate::logging::escape_controls;
            for h in &rep.corrupt {
                let name = db.name_for_hash(h).unwrap_or_else(|_| short_hash(h));
                text.push_str(&format!("{}  ({})\n", esc(&name), esc(h)));
            }
        }
        if !rep.unreadable.is_empty() {
            text.push_str(&format!("\n{}\n", tr!(VerifyLogUnreadable)));
            let esc = crate::logging::escape_controls;
            for (h, e) in &rep.unreadable {
                let name = db.name_for_hash(h).unwrap_or_else(|_| short_hash(h));
                text.push_str(&format!(
                    "{}  ({}): {}\n",
                    esc(&name),
                    esc(h),
                    esc(&e.to_string())
                ));
            }
        }
        drop(db);
        crate::logging::write_private(&path, text.as_bytes())?;
        let mut logs: Vec<_> = std::fs::read_dir(&dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("verify-"))
            })
            .collect();
        logs.sort();
        while logs.len() > 50 {
            let _ = std::fs::remove_file(logs.remove(0));
        }
        Ok(path)
    }

    // ---- Faces ----

    fn face_crop_path(&self, face: i64) -> PathBuf {
        self.root
            .join("cache/faces")
            .join(format!("{:02x}", face & 0xff))
            .join(format!("{face}.jpg"))
    }

    /// Analyzes the photos not yet examined, in batches, until they run out or
    /// `cancel` becomes true. Clustering into people proceeds alongside: the
    /// state (people centers, pending groups) stays in memory and receives
    /// only the new faces of each batch. If there is nothing to analyze,
    /// nothing is loaded. `on_progress(analyzed, total)`.
    pub fn scan_faces(
        &self,
        models: &FaceModels,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(i64, i64),
    ) -> Result<()> {
        use rayon::prelude::*;
        let version = faces::ANALYSIS_VERSION;
        // Everything already analyzed: faces without a person were already
        // clustered at the end of the analysis that found them.
        if self.reader().faces_pending(version, 1)?.is_empty() {
            return Ok(());
        }
        let edits_at_start = self.db().person_edits();
        // Half of the cores: the app must stay responsive.
        let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(1));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("faces-{i}"))
            .build()?;
        // Count once only, then in memory.
        let (mut done, mut total) = self.reader().faces_progress(version)?;
        on_progress(done, total);
        // The state of the previous analysis, if nobody touched people and
        // faces in the meantime: comparing all faces without a person with
        // each other again costs their number squared.
        let cached = {
            let mut g = self.face_cluster.lock().unwrap_or_else(|e| e.into_inner());
            // From here deleted faces pile up for this analysis (see
            // `forget_faces`), until the end (even with an error).
            *self.forget_pending() = Some(Vec::new());
            g.take().filter(|(e, _)| *e == edits_at_start)
        };
        let _pending = PendingForgetGuard(self);
        // Rebuilt from the catalog: the faces it contains (those of the
        // snapshot read and those added by the analysis). A deleted face that
        // is not part of it is not removed: the snapshot already excluded it,
        // and removing it again would subtract it twice.
        // `None` with the clustering taken from the cache (there every
        // deletion arrives only once).
        let mut known: Option<std::collections::HashSet<i64>> = None;
        let mut cl = match cached {
            Some((_, cl)) => cl,
            None => {
                let (mut cl, ids) = self.rebuild_clusterer()?;
                known = Some(ids);
                self.apply_clusterer(&mut cl)?;
                // Deletions that arrived while the new people were written.
                self.drain_forgotten(&mut cl, known.as_ref());
                cl
            }
        };
        // Also stops when the library is closed (restore, library switch):
        // the analysis must not keep it busy.
        while !cancel.load(Ordering::Relaxed) && !self.is_closed() {
            let ids = self.reader().faces_pending(version, FACES_BATCH)?;
            if ids.is_empty() {
                break;
            }
            let results: Vec<(i64, Option<Result<FacesFound>>)> = pool.install(|| {
                ids.par_iter()
                    .map(|&id| {
                        // On cancel, photos not yet started are skipped.
                        if cancel.load(Ordering::Relaxed) || self.is_closed() {
                            return (id, None);
                        }
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            self.analyze_faces(id, models)
                        }))
                        .unwrap_or_else(|_| Err(anyhow!(tr!(InternalError))));
                        (id, Some(r))
                    })
                    .collect()
            });
            // The whole batch in a single commit (one per photo costs an
            // fsync each); crops and clustering afterwards, without the
            // catalog.
            let mut saved: Vec<(Vec<i64>, Vec<RgbImage>, Vec<faces::Face>)> = Vec::new();
            let mut removed: Vec<crate::db::RemovedFace> = Vec::new();
            {
                let db = self.db();
                db.atomic(|| {
                    for (id, r) in results {
                        match r {
                            None => continue,
                            Some(Ok((found, crops))) => {
                                let (face_ids, gone) = db.save_faces(id, version, &found)?;
                                removed.extend(gone);
                                saved.push((face_ids, crops, found));
                            }
                            Some(Err(err)) => {
                                log::warn!("faces: item {id} cannot be analyzed: {err:#}");
                                db.mark_faces_done(id, version)?;
                            }
                        }
                        done += 1;
                    }
                    Ok(())
                })?;
            }
            self.remove_face_crops(&removed);
            // Faces removed by the re-analysis: out of the clustering too.
            cl.forget(&removed);
            for (face_ids, crops, found) in saved {
                for ((fid, crop), f) in face_ids.iter().zip(crops).zip(&found) {
                    // A crop not saved is regenerated when needed (see
                    // `face_image`): the face stays in the clustering.
                    if let Err(e) = thumbs::save_jpeg(
                        &image::DynamicImage::ImageRgb8(crop),
                        &self.face_crop_path(*fid),
                        FACE_QUALITY,
                    ) {
                        log::warn!("crop of face {fid} not saved: {e:#}");
                    }
                    cl.add(*fid, &f.embedding);
                    if let Some(k) = known.as_mut() {
                        k.insert(*fid);
                    }
                }
            }
            // Photos imported in the meantime: the total grows with them.
            total = total.max(done);
            on_progress(done, total);
            // Those deleted meanwhile by others (permanent deletion, import
            // cancelled), after adding the new faces: one of them may already
            // have been deleted. Then people appear while the analysis
            // proceeds.
            self.drain_forgotten(&mut cl, known.as_ref());
            self.apply_clusterer(&mut cl)?;
        }
        // Full pass only if the user changed people or faces in the meantime
        // (merges, names, corrections): the centers in memory are no longer
        // valid.
        let edits_now = self.db().person_edits();
        if !cancel.load(Ordering::Relaxed) && edits_now != edits_at_start {
            self.cluster_faces()?;
        } else if edits_now == edits_at_start && cl.memory_bytes() <= FACE_CACHE_MAX_BYTES {
            // With `face_cluster` held: a face deleted from here on finds the
            // clustering in the cache (see `forget_faces`).
            let mut g = self.face_cluster.lock().unwrap_or_else(|e| e.into_inner());
            self.drain_forgotten(&mut cl, known.as_ref());
            *self.forget_pending() = None;
            *g = Some((edits_now, cl));
        }
        self.db().optimize();
        Ok(())
    }

    /// The face clustering state is kept for the next analysis.
    #[doc(hidden)]
    pub fn face_cluster_cached(&self) -> bool {
        self.face_cluster
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Faces of a photo, with the crop of each.
    fn analyze_faces(&self, id: i64, models: &FaceModels) -> Result<FacesFound> {
        let a = self.asset(id)?;
        let (hash, ext, kind, orientation) = Self::display(&a);
        let m = self.materialize(&hash, &ext)?;
        let img =
            thumbs::render(&m.path, kind, &ext, orientation, faces::ANALYSIS_SIZE)?.into_rgb8();
        let found = models.analyze(&img)?;
        let crops = found
            .iter()
            .map(|f| faces::crop_face(&img, f.rect.map(f64::from), FACE_CROP))
            .collect();
        Ok((found, crops))
    }

    /// Clusters into people the faces that do not have one yet (full pass:
    /// centers of all people and all pending faces).
    pub fn cluster_faces(&self) -> Result<()> {
        *self.face_cluster.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let mut cl = faces::Clusterer::new(
            self.reader().person_sums()?,
            faces::SAME_PERSON,
            faces::MIN_GROUP,
        );
        for (id, v) in self.reader().unassigned_faces()? {
            cl.add(id, &v);
        }
        self.apply_clusterer(&mut cl)
    }

    /// Writes to the catalog what the clustering has decided so far and
    /// records in the clustering the people just created.
    fn apply_clusterer(&self, cl: &mut faces::Clusterer) -> Result<()> {
        let (assign, ready) = cl.take();
        if assign.is_empty() && ready.is_empty() {
            return Ok(());
        }
        let groups: Vec<Vec<i64>> = ready.iter().map(|g| g.0.clone()).collect();
        let now = chrono::Utc::now().timestamp();
        let created = self.db().apply_clusters(&assign, &groups, now)?;
        for (p, (_, sum)) in created.into_iter().zip(&ready) {
            cl.add_person(p, sum);
        }
        Ok(())
    }

    /// Square image of a face (generated from the thumbnail if missing).
    pub fn face_image(&self, face: i64) -> Result<PathBuf> {
        let dest = self.face_crop_path(face);
        if thumbs::usable(&dest) {
            return Ok(dest);
        }
        let (asset, rect) = self
            .reader()
            .face_rect(face)?
            .ok_or_else(|| anyhow!(tr!(FaceNotFound, id = face)))?;
        let a = self.asset(asset)?;
        let (hash, ..) = Self::display(&a);
        let img = match open_cached_or_drop(&self.thumb_path(&hash)) {
            Some(img) => img,
            None => thumbs::open_cached(&self.thumbnail(asset)?)?,
        }
        .into_rgb8();
        let crop = faces::crop_face(&img, rect, FACE_CROP);
        thumbs::save_jpeg(&image::DynamicImage::ImageRgb8(crop), &dest, FACE_QUALITY)?;
        Ok(dest)
    }

    /// Deletes the cached crops of faces deleted from the catalog.
    fn remove_face_crops(&self, faces: &[crate::db::RemovedFace]) {
        for f in faces {
            let _ = std::fs::remove_file(self.face_crop_path(f.id));
        }
    }

    /// Faces deleted from the catalog (permanent deletion, import cancelled):
    /// crops removed and out of the clustering state kept in memory, which
    /// stays valid for the other faces.
    pub(crate) fn forget_faces(&self, faces: &[crate::db::RemovedFace]) {
        if faces.is_empty() {
            return;
        }
        self.remove_face_crops(faces);
        let mut g = self.face_cluster.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, cl)) = g.as_mut() {
            cl.forget(faces);
        } else if let Some(pending) = self.forget_pending().as_mut() {
            // An analysis has the clustering outside the cache: it will remove
            // them itself (see `drain_forgotten`).
            pending.extend_from_slice(faces);
        }
    }

    fn forget_pending(&self) -> MutexGuard<'_, Option<Vec<crate::db::RemovedFace>>> {
        self.face_forget_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Removes from the clustering of a running analysis the faces deleted in
    /// the meantime. With `known` (clustering rebuilt from the catalog, see
    /// `scan_faces`) only those it contains: the others were already excluded
    /// from the catalog snapshot.
    fn drain_forgotten(
        &self,
        cl: &mut faces::Clusterer,
        known: Option<&std::collections::HashSet<i64>>,
    ) {
        let mut gone = self
            .forget_pending()
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default();
        if let Some(k) = known {
            gone.retain(|f| k.contains(&f.id));
        }
        cl.forget(&gone);
    }

    /// Clustering rebuilt from a consistent snapshot of the catalog (see
    /// `Db::face_cluster_snapshot`), with the ids of the faces it contains.
    /// The list of deleted faces is already active (`forget_pending`), taken
    /// and emptied before the read: deletions that arrived during the read
    /// are applied here, only to the faces of the snapshot.
    fn rebuild_clusterer(&self) -> Result<(faces::Clusterer, std::collections::HashSet<i64>)> {
        let snap = self.reader().face_cluster_snapshot()?;
        let mut cl = faces::Clusterer::new(snap.sums, faces::SAME_PERSON, faces::MIN_GROUP);
        for (id, v) in &snap.unassigned {
            cl.add(*id, v);
        }
        self.drain_forgotten(&mut cl, Some(&snap.ids));
        Ok((cl, snap.ids))
    }

    // ---- Maintenance ----

    /// Keeps the preview cache under `max_bytes`, deleting the oldest (they
    /// are regenerated when needed). Returns the bytes freed.
    pub fn trim_previews(&self, max_bytes: u64) -> u64 {
        if self.is_closed() {
            return 0;
        }
        let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> =
            walkdir::WalkDir::new(self.root.join("cache/previews"))
                .min_depth(2)
                .max_depth(2)
                .into_iter()
                .flatten()
                .filter(|e| e.file_type().is_file())
                .filter_map(|e| {
                    let md = e.metadata().ok()?;
                    Some((
                        md.modified().unwrap_or(std::time::UNIX_EPOCH),
                        md.len(),
                        e.into_path(),
                    ))
                })
                .collect();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        if total <= max_bytes {
            return 0;
        }
        files.sort_by_key(|f| f.0);
        let mut freed = 0;
        for (_, size, path) in files {
            // Library closing: stop (the cache is regenerated).
            if total <= max_bytes || self.is_closed() {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= size;
                freed += size;
            }
        }
        freed
    }

    /// Deletes temporary files left by interrupted operations (older than one
    /// hour): writes of originals, caches and backups, recovery folders,
    /// catalog of a half-done restore.
    /// Returns (files deleted, bytes freed).
    pub fn sweep_temps(&self) -> (usize, u64) {
        if self.is_closed() {
            return (0, 0);
        }
        let r = &self.root;
        let mut found = self.store.stale_temps();
        found.extend(stale_temps_in(&r.join("cache"), 1));
        for cache in [
            "cache/thumbs",
            "cache/thumbs-s",
            "cache/previews",
            "cache/faces",
            "edits",
        ] {
            // Library closing: no more folders to walk.
            if self.is_closed() {
                return (0, 0);
            }
            found.extend(stale_temps_in(&r.join(cache), 2));
        }
        found.extend(stale_temps_in(&r.join("backups"), 1));
        for name in RESTORE_TEMPS {
            let p = r.join(name);
            if is_stale(&p) {
                found.push(p);
            }
        }
        remove_all(found, &|| self.is_closed())
    }

    /// Removes external editor working copies untouched for longer than
    /// `max_age`: no file in the item's folder (the copy and the edit files
    /// next to it) has changed since; opening the photo in the editor from
    /// the app (`edit_copy`) renews the date. Only the working copy itself is
    /// removed, and only if it is still identical to the original (same
    /// hash): a copy modified by the editor, the edit files and any other
    /// file saved next to it (e.g. an export from the editor) stay.
    /// Reopening the photo recreates the copy from the original and the
    /// editor finds its edits again. Returns (copies deleted, bytes freed).
    pub fn expire_edit_copies(&self, max_age: std::time::Duration) -> (usize, u64) {
        let age = |p: &Path| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
        };
        let (mut n, mut bytes) = (0, 0);
        for dir in std::fs::read_dir(self.edits_dir())
            .into_iter()
            .flatten()
            .flatten()
        {
            let files: Vec<PathBuf> = std::fs::read_dir(dir.path())
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && !p
                            .file_name()
                            .is_some_and(|n| n.to_string_lossy().starts_with('.'))
                })
                .collect();
            // The most recent of copy and edit files decides.
            let all_old = files.iter().all(|p| age(p).is_some_and(|a| a > max_age));
            if !all_old || self.is_closed() {
                continue;
            }
            // Folder of an item still in the catalog: only its copy.
            let Some(id) = dir.file_name().to_str().and_then(|n| n.parse::<i64>().ok()) else {
                continue;
            };
            let Ok(a) = self.asset(id) else { continue };
            let copy = self.edit_copy_path(&a);
            if !files.contains(&copy) {
                continue;
            }
            // Check and deletion one at a time, right after each other: the
            // editor has less time to modify the copy in between.
            match file_hash(&copy) {
                Ok(h) if h == a.hash => {
                    let (dn, dbytes) = remove_all(vec![copy], &|| self.is_closed());
                    n += dn;
                    bytes += dbytes;
                }
                Ok(_) => {}
                Err(e) => log::warn!("{}: working copy not read: {e}", copy.display()),
            }
        }
        (n, bytes)
    }

    /// Full verification: re-reads all originals (see
    /// [`verify_originals`](Self::verify_originals)) and, with `regenerate`,
    /// regenerates the caches (normal and small thumbnails, previews already
    /// present, external editor working copies). Every file is replaced in
    /// place (write and atomic rename), so the grid is never left without
    /// images. Uses half of the cores; `cancel` interrupts (what was found is
    /// returned).
    pub fn rebuild(
        &self,
        cancel: &AtomicBool,
        regenerate: bool,
        on_progress: &(dyn Fn(RebuildPhase, usize, usize) + Sync),
    ) -> Result<VerifyReport> {
        use rayon::prelude::*;
        let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(1));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("rebuild-{i}"))
            .build()?;

        let bad = pool.install(|| {
            self.verify_originals(cancel, &|d, t| on_progress(RebuildPhase::Verify, d, t))
        })?;
        if cancel.load(Ordering::Relaxed) || !regenerate {
            return Ok(bad);
        }

        let ids = self.reader().display_ids()?;
        let total = ids.len();
        let count = AtomicUsize::new(0);
        on_progress(RebuildPhase::Caches, 0, total);
        pool.install(|| {
            ids.par_iter().for_each(|&id| {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.regenerate_caches(id)
                }))
                .unwrap_or_else(|_| Err(anyhow!(tr!(InternalError))));
                if let Err(err) = r {
                    log::warn!("cache of item {id} not regenerated: {err:#}");
                }
                let n = count.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_multiple_of(500) {
                    self.trim_previews(PREVIEW_CACHE_MAX);
                }
                on_progress(RebuildPhase::Caches, n, total);
            })
        });
        self.trim_previews(PREVIEW_CACHE_MAX);
        // The images were rewritten with the same names: the UI must re-read
        // them.
        self.db().bump_cache_gen(0)?;
        Ok(bad)
    }

    /// Regenerates thumbnails, preview (only if already there: previews are
    /// created when the photo is opened) and working copy of an item.
    fn regenerate_caches(&self, id: i64) -> Result<()> {
        let a = self.asset(id)?;
        let (hash, ext, kind, _) = Self::display(&a);
        let t = self.thumb_set(&a);
        let preview = self.preview_path(&hash);
        // A single decode: if the large preview is needed, the thumbnail is
        // derived from it.
        let rendered =
            if kind != Kind::Video && !thumbs::browser_native(&ext) && thumbs::usable(&preview) {
                self.render_display(&a, thumbs::PREVIEW_SIZE)
                    .and_then(|big| {
                        thumbs::save_jpeg(&big, &preview, thumbs::PREVIEW_QUALITY)?;
                        Ok(thumbs::downscale(&big, thumbs::THUMB_SIZE))
                    })
            } else {
                self.render_display(&a, thumbs::THUMB_SIZE)
            };
        let base = rendered.inspect_err(|_| thumbs::mark_failed(&t.base_big))?;
        thumbs::save_thumb_pair(&base, &t.base_big, &t.base_small)?;
        if let Some(adj) = &t.adj {
            self.write_adjusted_thumbs(&t, &base, adj)?;
        }
        // The working copy for external editors is not touched: if it differs
        // from the original it is almost always because the editor saved over
        // it, and rewriting it would lose that work. It is always written
        // atomically, so there is no "half" copy to repair.
        Ok(())
    }

    /// Folder and path of an item's working copy for external editors:
    /// `edits/<id>/<original name>`.
    fn edit_copy_path(&self, a: &AssetDetail) -> PathBuf {
        let name = Path::new(&a.filename)
            .file_name()
            .map(|n| n.to_owned())
            .unwrap_or_else(|| format!("{}.{}", a.id, a.ext).into());
        self.edits_dir().join(a.id.to_string()).join(name)
    }

    /// Working copy of the original for an external editor (created if
    /// missing). If it already exists, its modification date is renewed: the
    /// cleanup of unused copies counts from here. The original in the library
    /// is never touched.
    pub fn edit_copy(&self, id: i64) -> Result<PathBuf> {
        let a = self.asset(id)?;
        let dest = self.edit_copy_path(&a);
        if dest.is_file() {
            // Used now: the copy expiry restarts from here.
            let renewed = std::fs::File::options()
                .write(true)
                .open(&dest)
                .and_then(|f| f.set_modified(std::time::SystemTime::now()));
            if let Err(e) = renewed {
                log::warn!("{}: working copy date not renewed: {e}", dest.display());
            }
        } else {
            self.write_edit_copy(&a, &dest)?;
        }
        Ok(dest)
    }

    /// Writes the working copy atomically and verified. An uncompressed
    /// original is cloned (on APFS it takes no space until the editor
    /// modifies it); never a link to the store file, which the editor might
    /// modify.
    fn write_edit_copy(&self, a: &AssetDetail, dest: &Path) -> Result<()> {
        let dir = dest.parent().context("edits")?;
        std::fs::create_dir_all(dir)?;
        let codec = Codec::parse(&a.codec)?;
        if codec == Codec::Raw {
            // `std::fs::copy` clones only to a file that does not exist yet.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let tmp = dir.join(format!(".tmp-edit-{}-{nanos}", std::process::id()));
            let res = (|| -> Result<()> {
                std::fs::copy(self.store.path_for(&a.hash), &tmp)?;
                let mut hasher = blake3::Hasher::new();
                hasher.update_reader(std::fs::File::open(&tmp)?)?;
                anyhow::ensure!(
                    hasher.finalize().to_hex().as_str() == a.hash,
                    tr!(WorkingCopyMismatch)
                );
                let f = std::fs::File::options().write(true).open(&tmp)?;
                // The clone keeps the original's date: the copy is born now.
                f.set_modified(std::time::SystemTime::now())?;
                crate::store::full_sync(&f)?;
                std::fs::rename(&tmp, dest)?;
                Ok(())
            })();
            if res.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            return res;
        }
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        let h = {
            let mut w = std::io::BufWriter::new(tmp.as_file_mut());
            let h = self.store.copy_to(&a.hash, codec, &mut w)?;
            // Flushing the buffer may fail (e.g. disk full): it must be checked.
            std::io::Write::flush(&mut w)?;
            h
        };
        anyhow::ensure!(h == a.hash, tr!(WorkingCopyMismatch));
        crate::store::full_sync(tmp.as_file())?;
        tmp.persist(dest)?;
        Ok(())
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // No longer open. It stops counting among the live instances only
        // later, when `lock` is closed (after the connections).
        self.closed.store(true, Ordering::SeqCst);
        // Catalog replaced by a restore: this connection is on the old file,
        // nothing is written. Instance let go: the session belongs to the one
        // opened in its place.
        if catalog_generation(&self.root) != self.generation
            || self.abandoned.load(Ordering::SeqCst)
        {
            return;
        }
        self.close_session();
        // Query planner statistics updated at closing.
        self.db().optimize();
    }
}

/// Number stored in `meta` (0 if missing or not a number; a read error is
/// logged).
fn meta_number(db: &Db, key: &str) -> u64 {
    match db.meta_get(key) {
        Ok(v) => v.and_then(|v| v.parse().ok()).unwrap_or(0),
        Err(e) => {
            log::warn!("{key}: value not read from the catalog: {e:#}");
            0
        }
    }
}

/// Outcome of re-reading an original.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BlobCheck {
    Ok,
    Corrupt,
    /// Disk, memory or decoder error (with the message): says nothing about
    /// the content.
    Unreadable(String),
}

/// Outcome of [`Library::delete_blob_if_unreferenced`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlobDelete {
    /// File deleted.
    Deleted,
    /// The catalog still uses that content: the file stays.
    Referenced,
    /// The file was already gone.
    Missing,
    /// Not deleted (e.g. file open on Windows): recorded to retry at the next
    /// opening.
    Retry,
    /// Invalid hash: no path, no deletion.
    InvalidHash,
}

/// Re-reads an original (verification and end-of-import check): a disk error
/// is not damaged content.
pub(crate) fn check_blob(store: &BlobStore, hash: &str, codec: Codec) -> BlobCheck {
    classify_check(store.verify(hash, codec))
}

/// Outcome of a re-read. Corrupt only if the content does not match the hash
/// or is not a valid stream (see `store::is_content_error`): any other error
/// (disk, memory, decoder creation, internal errors, or unrecognized) leaves
/// the original unreadable, i.e. kept and to re-check, never deleted.
fn classify_check(r: Result<bool>) -> BlobCheck {
    match r {
        Ok(true) => BlobCheck::Ok,
        Ok(false) => BlobCheck::Corrupt,
        Err(e) if !is_io_error(&e) && crate::store::is_content_error(&e) => BlobCheck::Corrupt,
        Err(e) => BlobCheck::Unreadable(format!("{e:#}")),
    }
}

/// Start of a hash, for messages.
pub(crate) fn short_hash(h: &str) -> String {
    h.chars().take(12).collect()
}

/// Outcome of the verification of the originals.
#[derive(Debug, Clone, Default)]
pub struct VerifyReport {
    /// Originals checked.
    pub checked: usize,
    /// Hashes of the originals whose content no longer matches.
    pub corrupt: Vec<String>,
    /// Hashes of the originals that could not be read, with the error.
    pub unreadable: Vec<(String, String)>,
    /// Verification interrupted before the end.
    pub cancelled: bool,
    /// Full verification log, if it could be written.
    pub log_file: Option<PathBuf>,
    /// The catalog could not be updated with the outcome (the corrupt flags
    /// stay as before): the error message.
    pub mark_error: Option<String>,
    /// The log could not be written: the error message.
    pub log_error: Option<String>,
}

/// The error comes from the disk (read, missing file, permissions), not from
/// the content: an operating system error somewhere in the chain.
fn is_io_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>().is_some_and(|io| {
            io.raw_os_error().is_some()
                || matches!(
                    io.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                )
        })
    })
}

/// Moves external editor working copies (with their edit files) from
/// `cache/edit`, where they lived up to 0.1.4, to `edits/`: the cache must
/// stay fully deletable. Nothing is lost: if `edits/` already has a file with
/// the same name, the most recent stays and the other is moved next to it
/// with a suffix. What cannot be moved (file open in an editor) stays where it
/// is and is retried at the next opening.
fn migrate_edit_dir(root: &Path) {
    let old = root.join("cache/edit");
    let Ok(entries) = std::fs::read_dir(&old) else {
        return;
    };
    let new = root.join("edits");
    if std::fs::create_dir_all(&new).is_err() {
        return;
    }
    // What is not moved stays in `cache/edit`: no cache cleanup touches it
    // (see `sweep_temps`), and it is retried at the next opening.
    for e in entries.flatten() {
        let target = new.join(e.file_name());
        match rename_no_replace(&e.path(), &target) {
            Ok(()) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                log::warn!("{}: not moved to edits/: {err}", e.path().display());
                continue;
            }
        }
        // Folder already present: file by file, without losing anything.
        if e.path().is_dir() {
            if let Err(err) = std::fs::create_dir_all(&target) {
                log::warn!("{}: folder not created: {err}", target.display());
                continue;
            }
            for f in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
                let t = target.join(f.file_name());
                if let Err(err) = move_keeping_newer(&f.path(), &t) {
                    log::warn!("{}: not moved to edits/: {err}", f.path().display());
                }
            }
            // Only if empty by now.
            let _ = std::fs::remove_dir(e.path());
        } else {
            log::warn!(
                "{}: edits/ already has a file with the same name, it stays in cache/edit",
                e.path().display()
            );
        }
    }
    // Only if empty by now.
    let _ = std::fs::remove_dir(&old);
}

/// Renames `src` to `dest` without ever replacing a file or folder that is
/// already there (error `AlreadyExists`). On macOS (`renamex_np` with
/// `RENAME_EXCL`) and Linux (`renameat2` with `RENAME_NOREPLACE`) the check is
/// atomic; where the system or file system does not offer it (Windows, some
/// disks) it checks and then renames: there remains an instant in which a new
/// file with the same name might appear, an accepted risk because nobody
/// else writes in those folders during the migration.
fn rename_no_replace(src: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
    {
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(src.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(dest.as_os_str().as_bytes())?;
        // SAFETY: two valid, NUL-terminated C strings for the whole call.
        #[cfg(target_os = "macos")]
        let r = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        // SAFETY: as above; paths relative to the current directory like `rename`.
        #[cfg(target_os = "linux")]
        let r = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if r == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        // Not supported by this system or file system: fall back below.
        let unsupported = matches!(
            err.raw_os_error(),
            Some(libc::EINVAL) | Some(libc::ENOTSUP) | Some(libc::ENOSYS)
        );
        if !unsupported {
            return Err(err);
        }
    }
    if std::fs::symlink_metadata(dest).is_ok() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    std::fs::rename(src, dest)
}

/// Moves `src` to `dest`. If `dest` already exists, the most recently
/// modified file stays in its place and the other goes next to it with the
/// suffix `-cache-edit` (or `-cache-edit-2`…): neither is lost.
fn move_keeping_newer(src: &Path, dest: &Path) -> std::io::Result<()> {
    match rename_no_replace(src, dest) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        r => return r,
    }
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = dest
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mut i = 1;
    let side = loop {
        let n = if i == 1 {
            format!("{stem}-cache-edit{ext}")
        } else {
            format!("{stem}-cache-edit-{i}{ext}")
        };
        let p = dest.with_file_name(n);
        if !p.exists() {
            break p;
        }
        i += 1;
    };
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    if mtime(src) > mtime(dest) {
        // The cache one is newer: it takes the place, the other goes next to it.
        rename_no_replace(dest, &side)?;
        rename_no_replace(src, dest)
    } else {
        rename_no_replace(src, &side)
    }
}

/// Prepares in `tmp` the backup `src` to restore, with its WAL and index if it
/// has them (copied together, then checkpointed into the catalog and
/// removed). The backup's trash restarts from now (the 30-day automatic
/// cleanup must not immediately delete items trashed long before) and the
/// deletions to retry recorded in the backup no longer apply: the two things
/// together, and if they fail the restore is not done. The rest (cache
/// counter, catalog-changed mark) is tried one step at a time: an error ends
/// up in the log. At the end the file is synced to disk.
fn prepare_restored(src: &Path, tmp: &Path, old_gen: i64, library_id: Option<&str>) -> Result<()> {
    let side = |p: &Path, ext: &str| {
        let mut s = p.as_os_str().to_owned();
        s.push(ext);
        PathBuf::from(s)
    };
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(side(tmp, ext));
    }
    std::fs::copy(src, tmp)?;
    for ext in ["-wal", "-shm"] {
        if side(src, ext).exists() {
            std::fs::copy(side(src, ext), side(tmp, ext))?;
        }
    }
    {
        let db = Db::open(tmp)?;
        db.atomic(|| {
            db.refresh_trash_dates(chrono::Utc::now().timestamp())?;
            db.clear_pending_deletes()?;
            if let Some(id) = library_id {
                db.meta_set("library_id", id)?;
            }
            Ok(())
        })?;
        if let Err(e) = db.bump_cache_gen(old_gen) {
            log::warn!("restore: cache counter not updated: {e:#}");
        }
        if let Err(e) = db.meta_set(META_CHANGED, "1") {
            log::warn!("restore: catalog-changed mark not written: {e:#}");
        }
        // Everything in the main file: WAL and index are no longer needed.
        db.checkpoint_truncate()?;
    }
    for ext in ["-wal", "-shm"] {
        match std::fs::remove_file(side(tmp, ext)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    crate::store::full_sync_path(tmp)?;
    Ok(())
}

/// Removes the temporary files of a restore next to the catalog.
fn remove_restore_temps(root: &Path) {
    for t in RESTORE_TEMPS {
        if let Err(e) = std::fs::remove_file(root.join(t)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!("restore: {t} not removed: {e}");
            }
        }
    }
}

/// Puts the prepared catalog `tmp` in place of `path`. WAL and index of the
/// current catalog must really be removed: left next to the restored
/// catalog, SQLite would apply the old WAL pages to the backup.
/// First the index (it is recreated from the WAL), then the WAL: if one
/// cannot be removed (antivirus, indexing on Windows) stop here, the temps
/// are removed and the current catalog stays as it was, with its WAL. The
/// generation advances only after that, and before the rename: no instant in
/// which the new catalog has the old generation. If the rename fails the
/// current catalog reopens normally: its WAL was already checkpointed into
/// the main file (see `ensure_wal_checkpointed`) or, if the catalog did not
/// open, it is kept in the "damaged" copy.
fn install_restored(root: &Path, tmp: &Path, path: &Path) -> Result<()> {
    for ext in ["-shm", "-wal"] {
        let mut side = path.as_os_str().to_owned();
        side.push(ext);
        let side = PathBuf::from(side);
        match std::fs::remove_file(&side) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                remove_restore_temps(root);
                return Err(anyhow::Error::from(e)
                    .context(side.display().to_string())
                    .context(tr!(RestoreNotCompleted)));
            }
        }
    }
    // From here the catalog is another one: instances still alive on the old
    // one must no longer write to it (see `Drop`).
    bump_catalog_generation(root);
    if let Err(e) = std::fs::rename(tmp, path) {
        remove_restore_temps(root);
        return Err(anyhow::Error::from(e)
            .context(format!("{} -> {}", tmp.display(), path.display()))
            .context(tr!(RestoreNotCompleted)));
    }
    Ok(())
}

/// The WAL of the catalog in `path` holds nothing more (missing or empty):
/// everything is in the main file, and removing it loses no changes.
fn ensure_wal_checkpointed(path: &Path) -> Result<()> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    match std::fs::metadata(&wal) {
        Ok(m) if m.len() > 0 => Err(anyhow!(tr!(LibraryBusy)).context(wal.display().to_string())),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow::Error::from(e).context(wal.display().to_string())),
    }
}

/// Temporary files of a restore next to the catalog (the backup being
/// prepared and its WAL and index): the first is the one that takes the place
/// of `library.db`. If they remain (interrupted restore), the temp cleanup
/// removes them.
const RESTORE_TEMPS: [&str; 3] = [
    "library.db.restore",
    "library.db.restore-wal",
    "library.db.restore-shm",
];

/// Aside copies of the current catalog (with WAL and index) made at the start
/// of a restore, in the backup folder. If not needed (the regular backup
/// succeeded) they are removed on drop.
struct AsideCopy {
    /// (extension: "", "-wal", "-shm"; aside copy)
    files: Vec<(&'static str, PathBuf)>,
    /// Backup folder: while the copy lives, the temp cleanup does not touch
    /// the aside copies (see `restore_aside_begin`).
    dir: PathBuf,
}

impl AsideCopy {
    fn make(root: &Path, dir: &Path) -> Result<Self> {
        crate::db::restore_aside_begin(dir);
        // From here the drop removes the entry, even if the copy fails.
        let mut me = Self {
            files: Vec::new(),
            dir: dir.to_path_buf(),
        };
        for ext in ["", "-wal", "-shm"] {
            let cur = root.join(format!("library.db{ext}"));
            if !cur.exists() {
                continue;
            }
            let aside = dir.join(format!(
                "library.db{ext}{}",
                crate::db::RESTORE_ASIDE_SUFFIX
            ));
            // On drop a half-made copy is removed too.
            me.files.push((ext, aside.clone()));
            std::fs::copy(&cur, &aside)?;
            // The copy may have the catalog's date (macOS, Linux): with the
            // current one no cleanup takes it for an old leftover.
            std::fs::File::options()
                .write(true)
                .open(&aside)?
                .set_modified(std::time::SystemTime::now())?;
            crate::store::full_sync_path(&aside)?;
        }
        Ok(me)
    }

    /// The copies become a "damaged" backup (free name: never over
    /// another), synced to disk with the folder. If something fails, the files
    /// already renamed are removed and the error is returned.
    fn keep_as_damaged(mut self, dir: &Path) -> Result<PathBuf> {
        if !self.files.iter().any(|(ext, _)| ext.is_empty()) {
            anyhow::bail!(tr!(BackupNotCatalog));
        }
        let mut when = chrono::Local::now();
        let base = loop {
            let stamp = when.format("%Y%m%d-%H%M%S");
            let base = dir.join(format!("library-{stamp}-{DAMAGED_LABEL}.db"));
            let taken = ["", "-wal", "-shm"].iter().any(|ext| {
                let mut n = base.clone().into_os_string();
                n.push(ext);
                PathBuf::from(n).exists()
            });
            if !taken {
                break base;
            }
            when += chrono::Duration::seconds(1);
        };
        let files = std::mem::take(&mut self.files);
        let mut done: Vec<PathBuf> = Vec::new();
        // WAL and index first, the catalog last: a listed "damaged"
        // backup always has its files next to it.
        let mut order = files.clone();
        order.sort_by_key(|(ext, _)| ext.is_empty());
        for (ext, aside) in &order {
            let mut n = base.clone().into_os_string();
            n.push(ext);
            let dest = PathBuf::from(n);
            if let Err(e) = std::fs::rename(aside, &dest) {
                for d in &done {
                    let _ = std::fs::remove_file(d);
                }
                for (_, a) in &files {
                    let _ = std::fs::remove_file(a);
                }
                return Err(e.into());
            }
            done.push(dest);
        }
        crate::store::sync_dir(dir);
        Ok(base)
    }
}

impl Drop for AsideCopy {
    fn drop(&mut self) {
        for (_, p) in &self.files {
            match std::fs::remove_file(p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => log::warn!("{}: aside copy not removed: {e}", p.display()),
            }
        }
        crate::db::restore_aside_end(&self.dir);
    }
}

/// Label of the raw copy of a catalog that does not open (name of files on
/// disk: must not change).
const DAMAGED_LABEL: &str = "damaged";

/// Lock of a library: `library.lock` with pid and computer of the process
/// that holds it open, locked by the operating system while the process
/// lives. If the process dies (even without closing) the lock is released by
/// itself and the library can be taken again. Within the same process the
/// openings share the same lock.
///
/// On network disks the lock holds only if the protocol forwards it to the
/// server (SMB usually does; NFS and some NAS not always): two computers might
/// not see each other. Where the file system refuses locks altogether the
/// library opens anyway, with a warning in the UI (see `warning`), and at
/// least who last wrote the file is checked.
pub(crate) struct LibraryLock {
    file: Option<std::fs::File>,
    /// Lock file open on a file system that cannot lock: emptied at closing
    /// (see `clear_if_unlocked`).
    unlocked: Mutex<Option<std::fs::File>>,
    /// The file system cannot lock files: warning for the UI.
    warning: Option<String>,
    /// `Library` instances on this folder still alive, even if already closed
    /// with `Library::close` (their connections keep the catalog open): the
    /// restore refuses while there is one. Grows only while holding `LOCKS`
    /// (see `acquire_with`), drops when the instance's [`LiveLock`] is
    /// closed.
    live: AtomicUsize,
    /// A restore holds the folder exclusively (see [`ExclusiveLock`]): no
    /// opening until it has finished.
    restoring: AtomicBool,
    /// (Canonical) folder it applies to, as in the `LOCKS` list.
    key: PathBuf,
}

/// Shared lock held by a `Library` instance: while it lives, the instance
/// counts in `LibraryLock::live`.
pub(crate) struct LiveLock(Arc<LibraryLock>);

impl std::ops::Deref for LiveLock {
    type Target = LibraryLock;
    fn deref(&self) -> &LibraryLock {
        &self.0
    }
}

impl Drop for LiveLock {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Lock held exclusively by a restore: while it lives, every opening of the
/// same folder in this process is refused (library busy).
pub(crate) struct ExclusiveLock(Arc<LibraryLock>);

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        // Holding the lock list, like whoever checks the flag.
        let _reg = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        self.0.restoring.store(false, Ordering::SeqCst);
    }
}

static LOCKS: Mutex<Vec<(PathBuf, std::sync::Weak<LibraryLock>)>> = Mutex::new(Vec::new());

/// How long a lock held by this same process is retried: it is an instance
/// just closed that is still releasing the file.
const SAME_PROCESS_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Maximum bytes read from the lock file (pid and computer name): the file
/// may have been written by anyone with access to the disk.
const LOCK_FILE_MAX: u64 = 256;
/// Maximum length of the computer name shown in messages.
const LOCK_HOST_MAX: usize = 64;
/// Maximum digits of the pid (a u32 has at most 10).
const LOCK_PID_MAX: usize = 10;

/// Only printable characters (no control characters, Unicode line
/// separators, direction controls or zero-width characters), at most `max`:
/// the text ends up in messages and in the log.
fn printable(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{2028}' | '\u{2029}' | '\u{85}')
                && !crate::logging::is_invisible_format(*c)
        })
        .take(max)
        .collect()
}

/// Owner written in the lock file: (pid, computer). At most
/// [`LOCK_FILE_MAX`] bytes read; pid of digits only, name cleaned and
/// shortened.
fn lock_owner(path: &Path) -> Option<(String, String)> {
    use std::io::Read;
    // Only a regular file: a FIFO or a device in its place would block the
    // read (and a link would lead elsewhere).
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(LOCK_FILE_MAX)
        .read_to_end(&mut buf)
        .ok()?;
    parse_lock_owner(&String::from_utf8_lossy(&buf))
}

/// See [`lock_owner`].
fn parse_lock_owner(text: &str) -> Option<(String, String)> {
    let mut lines = text.lines();
    let pid: String = lines.next()?.trim().to_string();
    if pid.is_empty() || pid.len() > LOCK_PID_MAX || !pid.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let host = printable(lines.next().unwrap_or("").trim(), LOCK_HOST_MAX);
    Some((pid, host))
}

/// Is process `pid` on this computer still alive? When in doubt yes (not
/// checked on Windows).
fn pid_alive(pid: &str) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = pid.parse::<libc::pid_t>() else {
            return true;
        };
        if pid <= 0 {
            return true;
        }
        // SAFETY: signal 0 is not sent, only the pid is checked.
        let r = unsafe { libc::kill(pid, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Opens `library.lock` for writing. Does not follow symbolic links and
/// accepts only a regular file: in a library on a shared disk the file might
/// point elsewhere, and writing to it would destroy the target (another
/// catalog, an original).
fn open_lock_file(path: &Path) -> Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK: a FIFO in place of the file does not block the open.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    // On Windows the link is detected before opening it.
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        anyhow::bail!(tr!(LockFileNotAFile));
    }
    let f = match opts.open(path) {
        Ok(f) => f,
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => anyhow::bail!(tr!(LockFileNotAFile)),
        Err(e) => return Err(e.into()),
    };
    if !f.metadata()?.is_file() {
        anyhow::bail!(tr!(LockFileNotAFile));
    }
    Ok(f)
}

/// Writes this process into the lock file (from the start); an error is only
/// logged: the file is for the messages, the lock holds anyway.
fn write_lock_owner(f: &mut std::fs::File, me: &(String, String)) {
    use std::io::{Seek, Write};
    let res = f
        .set_len(0)
        .and_then(|_| f.seek(std::io::SeekFrom::Start(0)))
        .and_then(|_| write!(f, "{}\n{}\n", me.0, me.1))
        .and_then(|_| f.flush());
    if let Err(e) = res {
        log::warn!("library lock file not written: {e}");
    }
}

impl LibraryLock {
    /// Library lock, shared with the other openings of the same folder in
    /// this process. The instance counts among the live ones (see `live`)
    /// right away, while holding the lock list: a restore cannot slip in
    /// between the lock and the opening of the catalog.
    fn acquire(root: &Path) -> Result<LiveLock> {
        Self::acquire_with(root, true).map(LiveLock)
    }

    /// Like `acquire`, but refuses (library busy) if in this process there is
    /// still a live instance on the folder, even one already closed (e.g.
    /// maintenance that has not finished yet): for restoring a backup, which
    /// must not find open connections on the catalog.
    /// While the returned value lives the folder belongs to the restore:
    /// openings (even shared ones) are refused.
    fn acquire_unshared(root: &Path) -> Result<ExclusiveLock> {
        Self::acquire_with(root, false).map(ExclusiveLock)
    }

    fn acquire_with(root: &Path, share: bool) -> Result<Arc<Self>> {
        let key = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let path = root.join("library.lock");
        let me = (
            std::process::id().to_string(),
            printable(&host_name(), LOCK_HOST_MAX),
        );
        let started = std::time::Instant::now();
        // An instance of this process just closed (dead reference still in
        // the list): its file may still be locked for a moment. Remembered
        // between one attempt and the next.
        let mut recently_ours = false;
        loop {
            let mut reg = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(l) = reg
                .iter()
                .find(|(k, _)| *k == key)
                .and_then(|(_, w)| w.upgrade())
            {
                // A running restore excludes everyone; otherwise it is
                // shared, and a restore gets in only if no instance is still
                // alive.
                let restoring = l.restoring.load(Ordering::SeqCst);
                if !restoring && (share || l.live.load(Ordering::SeqCst) == 0) {
                    if share {
                        l.live.fetch_add(1, Ordering::SeqCst);
                    } else {
                        l.restoring.store(true, Ordering::SeqCst);
                    }
                    return Ok(l);
                }
                // First the list, then the reference: if `l` is the last one,
                // its drop takes `LOCKS` again (with the list still held it
                // would deadlock).
                drop(reg);
                drop(l);
                anyhow::bail!(tr!(LibraryBusy));
            }
            recently_ours |= reg.iter().any(|(k, w)| *k == key && w.strong_count() == 0);
            reg.retain(|(_, w)| w.strong_count() > 0);
            let mut f = open_lock_file(&path)?;
            match f.try_lock() {
                Ok(()) => {
                    write_lock_owner(&mut f, &me);
                    let l = Self::register(&mut reg, key, Some(f), None, None);
                    l.claim(share);
                    return Ok(l);
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    // On Windows the locked file cannot be read: no details.
                    let owner = lock_owner(&path);
                    let ours = recently_ours || owner.as_ref() == Some(&me);
                    if ours && started.elapsed() < SAME_PROCESS_LOCK_WAIT {
                        // Wait without holding the lock list: the other
                        // openings (and whoever is releasing) do not stop.
                        drop(f);
                        drop(reg);
                        std::thread::sleep(std::time::Duration::from_millis(25));
                        continue;
                    }
                    let who = match owner {
                        Some((pid, host)) if !host.is_empty() => format!("{host} (pid {pid})"),
                        _ => tr!(LockOwnerUnknown).to_string(),
                    };
                    return Err(crate::error::coded(
                        crate::error::ErrorKind::Locked,
                        tr!(LibraryLocked, who = who),
                    ));
                }
                // File system without locks (some network disks): open
                // anyway, but the UI warns. If the file says another computer
                // or process opened it last, that goes in the warning (it
                // might still be open there).
                Err(std::fs::TryLockError::Error(e)) => {
                    log::warn!("library lock not available: {e}");
                    let w = unlocked_warning(&mut f, &path, &me);
                    // The file stays open to empty it at closing.
                    let l = Self::register(&mut reg, key, None, Some(f), Some(w));
                    l.claim(share);
                    return Ok(l);
                }
            }
        }
    }

    /// Lock just registered (holding `LOCKS`): for one more instance
    /// (`share`) or for a restore.
    fn claim(&self, share: bool) {
        if share {
            self.live.fetch_add(1, Ordering::SeqCst);
        } else {
            self.restoring.store(true, Ordering::SeqCst);
        }
    }

    fn register(
        reg: &mut Vec<(PathBuf, std::sync::Weak<LibraryLock>)>,
        key: PathBuf,
        file: Option<std::fs::File>,
        unlocked: Option<std::fs::File>,
        warning: Option<String>,
    ) -> Arc<Self> {
        let l = Arc::new(Self {
            file,
            unlocked: Mutex::new(unlocked),
            warning,
            live: AtomicUsize::new(0),
            restoring: AtomicBool::new(false),
            key: key.clone(),
        });
        reg.push((key, Arc::downgrade(&l)));
        l
    }

    /// Without file system locks: empties the lock file (the library is no
    /// longer open here). With a real lock it is not needed: it is released
    /// by itself.
    pub(crate) fn clear_if_unlocked(&self) {
        let mut g = self.unlocked.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = g.as_mut() {
            if let Err(e) = f.set_len(0) {
                log::warn!("library lock file not emptied: {e}");
            }
        }
    }
}

/// Warning for a library on a file system without locks; the lock file is
/// rewritten with this process anyway. A process of this same computer that
/// is no longer alive does not count (missed closing).
fn unlocked_warning(f: &mut std::fs::File, path: &Path, me: &(String, String)) -> String {
    let other = lock_owner(path)
        .filter(|o| o != me)
        .filter(|(pid, host)| !(host == &me.1 && !pid_alive(pid)))
        .map(|(pid, host)| format!("{host} (pid {pid})"));
    write_lock_owner(f, me);
    match other {
        Some(who) => tr!(LockUnsupportedOther, who = who),
        None => tr!(LockUnsupported).to_string(),
    }
}

impl Drop for LibraryLock {
    fn drop(&mut self) {
        // Everything while holding the lock list: a new opening of the same
        // folder in this process (which writes the lock file while holding
        // `LOCKS`) cannot slip in between, so emptying does not erase the
        // owner it just wrote.
        let mut reg = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        // Only dead entries (this one included): a new opening of the same
        // folder, already registered, stays.
        let me: *const LibraryLock = self;
        reg.retain(|(_, w)| w.strong_count() > 0 && !std::ptr::eq(w.as_ptr(), me));
        // With the entry removed, without file system locks the file is
        // emptied; not if the same folder was reopened in the meantime (a live
        // entry with the same key): the file now says who opened it.
        if !reg.iter().any(|(k, _)| *k == self.key) {
            self.clear_if_unlocked();
        }
        // The file is released before letting go of `LOCKS`: whoever opens
        // again (and waits on `LOCKS`) finds it already free.
        drop(self.file.take());
        drop(
            self.unlocked
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
        );
        drop(reg);
    }
}

/// Name of this computer (for the library-in-use message).
fn host_name() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for its whole length.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            return String::from_utf8_lossy(&buf[..end]).into_owned();
        }
        String::new()
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

/// Catalog backups of a library, most recent first: (name, bytes).
fn backups_in(root: &Path) -> Vec<(String, u64)> {
    let dir = crate::db::backup_dir(&root.join("library.db"));
    let mut v: Vec<(String, u64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            (n.starts_with("library-")
                && n.ends_with(".db")
                && e.file_type().is_ok_and(|t| t.is_file()))
            .then(|| (n, e.metadata().map(|m| m.len()).unwrap_or(0)))
        })
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v
}

/// True for files (or folders) older than one hour.
fn is_stale(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|a| a.as_secs() > STALE_TEMP_SECS)
}

/// Old temporary files and folders in `dir`, up to `depth` levels: the names
/// of `tempfile` temps (`.tmp…`, also working copies), of backups being
/// written (`.library-….tmp`) and of the copies set aside during a restore
/// (`….restore-aside.tmp`).
pub(crate) fn stale_temps_in(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut walk = walkdir::WalkDir::new(dir)
        .min_depth(1)
        .max_depth(depth)
        .into_iter();
    while let Some(entry) = walk.next() {
        let Ok(e) = entry else { continue };
        let n = e.file_name().to_string_lossy();
        let temp = n.starts_with(".tmp")
            || (n.starts_with(".library-") && n.ends_with(".tmp"))
            || crate::db::is_restore_aside(&n);
        // Aside copies of a restore running in this process: still needed.
        let restoring = crate::db::is_restore_aside(&n)
            && e.path()
                .parent()
                .is_some_and(crate::db::restore_in_progress);
        if temp && !restoring {
            if e.file_type().is_dir() {
                // A temporary folder is removed whole: do not descend.
                walk.skip_current_dir();
            }
            if is_stale(e.path()) {
                out.push(e.into_path());
            }
        }
    }
    out
}

/// Deletes files and folders: (how many, bytes freed). Stops as soon as
/// `stop` is true (library closing).
fn remove_all(paths: Vec<PathBuf>, stop: &dyn Fn() -> bool) -> (usize, u64) {
    let mut n = 0;
    let mut bytes = 0;
    for p in paths {
        if stop() {
            break;
        }
        let (size, ok) = if p.is_dir() {
            let size = walkdir::WalkDir::new(&p)
                .into_iter()
                .flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum();
            (size, std::fs::remove_dir_all(&p).is_ok())
        } else {
            (
                std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
                std::fs::remove_file(&p).is_ok(),
            )
        };
        if ok {
            n += 1;
            bytes += size;
        }
    }
    (n, bytes)
}

/// Hash (blake3, like the originals) of a file's content.
fn file_hash(p: &Path) -> std::io::Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(std::fs::File::open(p)?)?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// Faces found in a photo, with the crop of each.
type FacesFound = (Vec<faces::Face>, Vec<RgbImage>);

/// Photos analyzed per batch: enough to keep the threads busy, few enough
/// for cancelling to be quick.
const FACES_BATCH: usize = 64;

/// Phases of the full library verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildPhase {
    /// Re-reading the originals.
    Verify,
    /// Regenerating thumbnails, previews and working copies.
    Caches,
}

/// Thumbnails of an item (see `Library::thumb_set`).
struct ThumbSet {
    hash: String,
    base_big: PathBuf,
    base_small: PathBuf,
    big: PathBuf,
    small: PathBuf,
    adj: Option<Adjustments>,
}

/// Side of the face crops (pixels).
const FACE_CROP: u32 = 192;
const FACE_QUALITY: u8 = 85;

/// Marker the backup copy (mirror) leaves in its folder.
pub const BACKUP_MARKER: &str = "photoapp-backup.json";
/// The same marker after the copy has been opened as a library.
pub const BACKUP_MARKER_DETACHED: &str = "photoapp-backup.detached.json";

/// Name of the detached marker up to 0.1.9: a copy that has it is
/// detached too (see [`BACKUP_MARKERS_DETACHED`]).
pub const LEGACY_BACKUP_MARKER_DETACHED: &str = "photoapp-backup.staccato.json";

/// Every name that marks a detached backup copy, current first.
pub const BACKUP_MARKERS_DETACHED: [&str; 2] =
    [BACKUP_MARKER_DETACHED, LEGACY_BACKUP_MARKER_DETACHED];

/// A backup copy opened as a library becomes a library of its own: new
/// identifier and marker set aside, so the backup copy of the original
/// library no longer writes over it (it would find a folder without its
/// marker and stop).
fn detach_backup_mirror(root: &Path, db: &Db) -> Result<()> {
    let marker = root.join(BACKUP_MARKER);
    if !marker.exists() {
        return Ok(());
    }
    let detached = root.join(BACKUP_MARKER_DETACHED);
    // Already detached in a previous opening (the marker could not be
    // renamed): the id does not change again, only the rename is retried.
    if !BACKUP_MARKERS_DETACHED
        .iter()
        .any(|m| root.join(m).exists())
    {
        let id = db.reset_library_id()?;
        log::warn!("backup copy opened as a library: detached (new id {id})");
    }
    // The backup checks the marker of the source library, not the catalog:
    // while the marker stays, the source library would write its catalog
    // here over this one. If it cannot be renamed (file locked by an
    // antivirus or a sync program) the "detached" marker is written next to
    // it, which the backup engine respects anyway. On a read-only disk
    // neither succeeds, but there the backup cannot write either.
    match std::fs::rename(&marker, &detached) {
        Ok(()) => crate::store::sync_dir(root),
        Err(e) => {
            log::warn!("backup marker not renamed: {e}");
            if !detached.exists() {
                let res = std::fs::write(&detached, b"{\"detached\":true}\n");
                match res {
                    Ok(()) => crate::store::sync_dir(root),
                    Err(e) => log::warn!("\"detached\" marker not written: {e}"),
                }
            }
        }
    }
    Ok(())
}

/// Extension from the first bytes of the content (to recover unnamed files).
pub fn sniff_ext(b: &[u8]) -> Option<&'static str> {
    let at = |i: usize, sig: &[u8]| b.get(i..i + sig.len()) == Some(sig);
    if at(0, &[0xFF, 0xD8, 0xFF]) {
        return Some("jpg");
    }
    if at(0, b"\x89PNG") {
        return Some("png");
    }
    if at(0, b"GIF8") {
        return Some("gif");
    }
    if at(0, b"RIFF") && at(8, b"WEBP") {
        return Some("webp");
    }
    if at(0, b"RIFF") && at(8, b"AVI ") {
        return Some("avi");
    }
    if at(0, b"BM") {
        return Some("bmp");
    }
    // Matroska / WebM (EBML): the type is written in the header.
    if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        let head = &b[..b.len().min(64)];
        return Some(if head.windows(4).any(|w| w == b"webm") {
            "webm"
        } else {
            "mkv"
        });
    }
    if at(4, b"ftyp") {
        let brand = b.get(8..12)?;
        return Some(match brand {
            b"heic" | b"heix" | b"hevc" | b"heim" | b"heis" | b"mif1" | b"msf1" => "heic",
            b"avif" | b"avis" => "avif",
            b"crx " => "cr3",
            b"qt  " => "mov",
            _ => "mp4",
        });
    }
    if at(0, b"FUJIFILMCCD-RAW") {
        return Some("raf");
    }
    // Sigma (Foveon), Minolta, Canon CRW (CIFF).
    if at(0, b"FOVb") {
        return Some("x3f");
    }
    if at(0, b"\0MRM") {
        return Some("mrw");
    }
    if at(0, b"II\x1a\0") && at(6, b"HEAPCCDR") {
        return Some("crw");
    }
    if at(0, b"II*\0") || at(0, b"MM\0*") {
        // TIFF and many RAWs have the same header: tell them apart by the
        // maker written in the first KB (the RAW reader looks at the content).
        let head = &b[..b.len().min(8192)];
        let has = |s: &[u8]| head.windows(s.len()).any(|w| w == s);
        return Some(if at(8, b"CR") || has(b"Canon") {
            "cr2"
        } else if has(b"NIKON") {
            "nef"
        } else if has(b"SONY") {
            "arw"
        } else if has(b"PENTAX") {
            "pef"
        } else if has(b"Leica") || has(b"DNG") {
            "dng"
        } else {
            "tif"
        });
    }
    if at(0, b"IIRO") || at(0, b"IIU\0") {
        return Some(if at(0, b"IIRO") { "orf" } else { "rw2" });
    }
    if at(4, b"moov") || at(4, b"mdat") || at(4, b"wide") {
        return Some("mov");
    }
    // Camcorder MPEG-TS (AVCHD .mts/.m2ts: 192-byte packets with a 4-byte
    // timestamp before the 0x47 sync byte; .ts: 188 bytes).
    let sync = |start: usize, step: usize| (0..3).all(|k| b.get(start + k * step) == Some(&0x47));
    if sync(4, 192) || sync(0, 188) {
        return Some("mts");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One imported photo in a new library.
    fn library_with_a_photo() -> (tempfile::TempDir, tempfile::TempDir, Library, i64) {
        let src = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        image::RgbImage::from_fn(64, 48, |x, y| {
            image::Rgb([(x * 2) as u8, (y * 3) as u8, 40])
        })
        .save(src.path().join("a.jpg"))
        .unwrap();
        let lib = Library::open(dir.path().join("T.photoapp")).unwrap();
        crate::import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        let id = lib.reader().grid(crate::db::Filter::All).unwrap()[0].0;
        (src, dir, lib, id)
    }

    #[test]
    fn auto_enhance_is_redone_when_the_editor_saves_meanwhile() {
        let (_src, _dir, lib, id) = library_with_a_photo();
        // The editor saves a crop while the first attempt is being computed:
        // the write is refused and the second attempt keeps the crop.
        let mut calls = Vec::new();
        let done = lib
            .auto_one_with(id, &mut |attempt| {
                calls.push(attempt);
                if attempt == 0 {
                    lib.set_adjustments(id, Some(r#"{"crop":[0,0,0.5,0.5]}"#))
                        .unwrap();
                }
            })
            .unwrap();
        assert!(done);
        assert_eq!(calls, [0, 1]);
        let saved: serde_json::Value =
            serde_json::from_str(&lib.asset(id).unwrap().adjustments.unwrap()).unwrap();
        assert_eq!(saved["crop"], serde_json::json!([0, 0, 0.5, 0.5]));
        assert!(saved.get("exposure").is_some());

        // Changed at every attempt: after three it fails and the last
        // adjustments saved by the editor stay.
        let err = lib
            .auto_one_with(id, &mut |_| {
                lib.set_adjustments(id, Some(r#"{"saturation":7}"#))
                    .unwrap()
            })
            .unwrap_err();
        assert_eq!(err.to_string(), tr!(AdjustmentsBusy).to_string());
        assert_eq!(
            lib.asset(id).unwrap().adjustments.as_deref(),
            Some(r#"{"saturation":7}"#)
        );

        // Moved to the Trash meantime: not written, skipped.
        let skipped = lib
            .auto_one_with(id, &mut |attempt| {
                if attempt == 0 {
                    lib.db().trash(&[id], Some(1)).unwrap();
                }
            })
            .unwrap();
        assert!(!skipped);
        assert_eq!(
            lib.asset(id).unwrap().adjustments.as_deref(),
            Some(r#"{"saturation":7}"#)
        );
    }

    #[test]
    fn thumb_fix_drops_only_derivatives_and_faces_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let h = "ab".repeat(32);
        let write = |rel: String| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
            p
        };
        let base = write(format!("cache/thumbs/ab/{h}.jpg"));
        let base_s = write(format!("cache/thumbs-s/ab/{h}.jpg"));
        let adj = write(format!("cache/thumbs/ab/{h}-0123456789.jpg"));
        let adj_s = write(format!("cache/thumbs-s/ab/{h}-0123456789.jpg"));
        let face = write("cache/faces/07/7.jpg".into());
        let preview = write(format!("cache/previews/ab/{h}.jpg"));
        // Names the app does not write: they stay.
        let other = write("cache/thumbs/ab/IMG-0001.jpg".into());
        let failed = write(format!("cache/thumbs/ab/{h}-failed"));
        drop_unreadable_thumb_derivatives(root);
        assert!(base.exists() && preview.exists() && other.exists() && failed.exists());
        assert!(!adj.exists() && !adj_s.exists() && !base_s.exists() && !face.exists());
        assert!(root.join(THUMB_FIX_MARKER).exists());
        // After the marker nothing is touched any more.
        let adj2 = write(format!("cache/thumbs/ab/{h}-9876543210.jpg"));
        drop_unreadable_thumb_derivatives(root);
        assert!(adj2.exists());
    }

    /// A cache folder that is a link to a photo folder must not be
    /// followed.
    #[cfg(unix)]
    #[test]
    fn thumb_fix_does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        let photos = dir.path().join("photos");
        std::fs::create_dir_all(&photos).unwrap();
        std::fs::create_dir_all(root.join("cache/thumbs")).unwrap();
        let h = "cd".repeat(32);
        let photo = photos.join(format!("{h}-0123456789.jpg"));
        std::fs::write(&photo, b"x").unwrap();
        std::os::unix::fs::symlink(&photos, root.join("cache/thumbs/cd")).unwrap();
        std::os::unix::fs::symlink(&photos, root.join("cache/thumbs-s")).unwrap();
        drop_unreadable_thumb_derivatives(&root);
        assert!(photo.exists());
    }

    #[test]
    fn unreadable_cached_thumb_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jpg");
        std::fs::write(&p, b"not a jpeg").unwrap();
        assert!(open_cached_or_drop(&p).is_none());
        assert!(!p.exists());
    }

    #[test]
    fn sniffs_videos_and_old_raws() {
        let mut avi = b"RIFF\0\0\0\0AVI LIST".to_vec();
        avi.resize(64, 0);
        assert_eq!(sniff_ext(&avi), Some("avi"));
        let mut webm = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x82, 0x84];
        webm.extend_from_slice(b"webm");
        assert_eq!(sniff_ext(&webm), Some("webm"));
        let mut mkv = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x82, 0x88];
        mkv.extend_from_slice(b"matroska");
        assert_eq!(sniff_ext(&mkv), Some("mkv"));
        let mut m2ts = vec![0u8; 192 * 3];
        for k in 0..3 {
            m2ts[4 + k * 192] = 0x47;
        }
        assert_eq!(sniff_ext(&m2ts), Some("mts"));
        let mut ts = vec![0u8; 188 * 3];
        for k in 0..3 {
            ts[k * 188] = 0x47;
        }
        assert_eq!(sniff_ext(&ts), Some("mts"));
        assert_eq!(sniff_ext(b"FOVb\x00\x00\x02\x00"), Some("x3f"));
        assert_eq!(sniff_ext(b"\0MRM\0\0\0\0"), Some("mrw"));
        assert_eq!(sniff_ext(b"II\x1a\0\0\0HEAPCCDR"), Some("crw"));
        assert_eq!(sniff_ext(b"any text"), None);
        // All recognized extensions are importable.
        for ext in ["avi", "webm", "mkv", "mts", "x3f", "mrw", "crw"] {
            assert!(
                crate::meta::classify(Path::new(&format!("x.{ext}"))).is_some(),
                "{ext}"
            );
        }
    }

    #[test]
    fn edit_copies_move_out_of_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        std::fs::create_dir_all(root.join("cache/edit/5")).unwrap();
        std::fs::create_dir_all(root.join("cache/edit/6")).unwrap();
        std::fs::create_dir_all(root.join("edits/6")).unwrap();
        std::fs::write(root.join("cache/edit/5/a.jpg.xmp"), b"x").unwrap();
        std::fs::write(root.join("cache/edit/6/b.pp3"), b"new").unwrap();
        std::fs::write(root.join("edits/6/b.pp3"), b"already").unwrap();
        std::fs::write(root.join("cache/edit/6/c.xmp"), b"c").unwrap();
        std::fs::write(root.join("edits/6/d.xmp"), b"new in edits").unwrap();
        std::fs::write(root.join("cache/edit/6/d.xmp"), b"old in cache").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(root.join("edits/6/b.pp3"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(root.join("cache/edit/6/d.xmp"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let lib = Library::open(&root).unwrap();
        // Move in the background after opening.
        assert!(root.join("cache/edit").exists());
        lib.after_open_maintenance();
        let e = lib.edits_dir();
        assert_eq!(std::fs::read(e.join("5/a.jpg.xmp")).unwrap(), b"x");
        assert!(e.join("6/c.xmp").exists());
        // Conflict: the newest in place, the other next to it with a suffix.
        assert_eq!(std::fs::read(e.join("6/b.pp3")).unwrap(), b"new");
        assert_eq!(
            std::fs::read(e.join("6/b-cache-edit.pp3")).unwrap(),
            b"already"
        );
        assert_eq!(std::fs::read(e.join("6/d.xmp")).unwrap(), b"new in edits");
        assert_eq!(
            std::fs::read(e.join("6/d-cache-edit.xmp")).unwrap(),
            b"old in cache"
        );
        // Nothing stays in the cache.
        assert!(!root.join("cache/edit").exists());
    }

    #[test]
    fn renames_never_replace_and_leftovers_survive_cache_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::write(d.join("a"), b"a").unwrap();
        std::fs::write(d.join("b"), b"b").unwrap();
        let err = rename_no_replace(&d.join("a"), &d.join("b")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(d.join("b")).unwrap(), b"b");
        std::fs::create_dir(d.join("c")).unwrap();
        std::fs::create_dir(d.join("e")).unwrap();
        assert!(rename_no_replace(&d.join("c"), &d.join("e")).is_err());
        rename_no_replace(&d.join("a"), &d.join("new")).unwrap();
        assert_eq!(std::fs::read(d.join("new")).unwrap(), b"a");
        // A file that is not moved (edits/ already has a folder with the same
        // name) stays in cache/edit, even after the cleanup.
        let root = d.join("L.photoapp");
        std::fs::create_dir_all(root.join("cache/edit")).unwrap();
        std::fs::create_dir_all(root.join("edits/7")).unwrap();
        std::fs::write(root.join("cache/edit/7"), b"rest").unwrap();
        let lib = Library::open(&root).unwrap();
        lib.after_open_maintenance();
        lib.sweep_temps();
        assert_eq!(std::fs::read(root.join("cache/edit/7")).unwrap(), b"rest");
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_that_is_a_link_never_touches_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        std::fs::create_dir_all(&root).unwrap();
        let victim = dir.path().join("victim.db");
        std::fs::write(&victim, b"precious content").unwrap();
        std::os::unix::fs::symlink(&victim, root.join("library.lock")).unwrap();
        let err = Library::open(&root).err().expect("opening refused");
        assert!(format!("{err:#}").contains("library.lock"), "{err:#}");
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious content");
        // A folder in place of the file is refused too.
        std::fs::remove_file(root.join("library.lock")).unwrap();
        std::fs::create_dir(root.join("library.lock")).unwrap();
        assert!(Library::open(&root).is_err());
    }

    #[test]
    fn library_lock_refuses_a_live_owner_and_takes_over_stale_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        std::fs::create_dir_all(&root).unwrap();
        // Lock left by a dead process: it is taken over.
        std::fs::write(root.join("library.lock"), b"999999\nother-mac\n").unwrap();
        let lib = Library::open(&root).unwrap();
        // On Windows the lock is mandatory: the locked file cannot be read.
        #[cfg(unix)]
        {
            let text = std::fs::read_to_string(root.join("library.lock")).unwrap();
            assert!(
                text.starts_with(&format!("{}\n", std::process::id())),
                "{text}"
            );
        }
        // Within the same process it is shared.
        let again = Library::open(&root).unwrap();
        drop((lib, again));
        // Another process (simulated with another locked handle) holds it.
        let other = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join("library.lock"))
            .unwrap();
        other.try_lock().unwrap();
        let err = Library::open(&root).err().expect("library in use");
        assert_eq!(
            crate::error::kind_of(&err),
            Some(crate::error::ErrorKind::Locked)
        );
        // Not even restoring a backup touches a library in use.
        let backup = Db::open(&root.join("library.db"))
            .unwrap()
            .backup(&root.join("library.db"), "manual")
            .unwrap();
        let name = backup.file_name().unwrap().to_string_lossy().into_owned();
        assert!(Library::restore_backup(&root, &name).is_err());
        drop(other);
        Library::restore_backup(&root, &name).unwrap();
        Library::open(&root).unwrap();
    }

    #[test]
    fn lock_file_owners_are_sanitised() {
        assert_eq!(
            parse_lock_owner("123\nhome-mac\n"),
            Some(("123".into(), "home-mac".into()))
        );
        // Non-numeric, empty or too long pid: no owner.
        for bad in ["", "\nhost", "12a\nhost", "-1\nhost", "12345678901\nhost"] {
            assert_eq!(parse_lock_owner(bad), None, "{bad:?}");
        }
        // Computer name: only printable characters, at most 64.
        let (_, host) = parse_lock_owner("7\nma\u{1b}[31mc\u{2028}x\u{7}").unwrap();
        assert_eq!(host, "ma[31mcx");
        // Text direction and zero width: removed.
        let (_, host) = parse_lock_owner("7\nab\u{202e}c\u{200b}d\u{2067}\u{feff}").unwrap();
        assert_eq!(host, "abcd");
        let (_, host) = parse_lock_owner(&format!("7\n{}", "h".repeat(500))).unwrap();
        assert_eq!(host.chars().count(), LOCK_HOST_MAX);
        // Huge file: only its start is read.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("library.lock");
        std::fs::write(&p, format!("42\n{}", "x".repeat(1 << 20))).unwrap();
        let (pid, host) = lock_owner(&p).unwrap();
        assert_eq!(pid, "42");
        assert!(host.len() <= LOCK_HOST_MAX);
        // A FIFO in place of the lock file: no read (which would hang), no
        // owner.
        #[cfg(unix)]
        {
            let fifo = dir.path().join("fifo.lock");
            let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
            // SAFETY: valid, NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            assert_eq!(lock_owner(&fifo), None);
        }
        // A process of this computer that no longer exists: not alive.
        assert!(pid_alive(&std::process::id().to_string()));
        #[cfg(unix)]
        assert!(!pid_alive("999999"));
    }

    #[test]
    fn restore_keeps_the_library_id() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        let lib = Library::open(&root).unwrap();
        let path = lib.backup_catalog("manual").unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        drop(lib);
        let id = Db::open_reader(&root.join("library.db"))
            .unwrap()
            .library_id()
            .unwrap();
        // Backup from before 0.1.6: without identifier.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("DELETE FROM meta WHERE key='library_id'", [])
            .unwrap();
        Library::restore_backup(&root, &name).unwrap();
        let after = Db::open_reader(&root.join("library.db"))
            .unwrap()
            .library_id()
            .unwrap();
        assert_eq!(after, id);
        // Backup with a different identifier (e.g. from when the library was
        // a backup copy): the current one wins.
        let lib = Library::open(&root).unwrap();
        let path = lib.backup_catalog("manual").unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        drop(lib);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("UPDATE meta SET value='other' WHERE key='library_id'", [])
            .unwrap();
        Library::restore_backup(&root, &name).unwrap();
        let after = Db::open_reader(&root.join("library.db"))
            .unwrap()
            .library_id()
            .unwrap();
        assert_eq!(after, id);
    }

    #[test]
    fn restore_refuses_a_library_open_in_this_process() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        let lib = Library::open(&root).unwrap();
        let name = lib
            .backup_catalog("manual")
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(LibraryLock::acquire_unshared(&root).is_err());
        assert!(Library::restore_backup(&root, &name).is_err());
        assert!(!lib.is_closed(), "the open instance stays as it was");
        // Closed or let go but still held by someone (e.g. maintenance): their
        // connections keep the catalog open, which on Windows could not be
        // replaced. The restore waits.
        let again = Library::open(&root).unwrap();
        lib.close();
        again.abandon();
        let e = Library::restore_backup(&root, &name).unwrap_err();
        assert_eq!(e.to_string(), tr!(LibraryBusy));
        drop(again);
        assert!(
            Library::restore_backup(&root, &name).is_err(),
            "the other one is still alive"
        );
        drop(lib);
        Library::restore_backup(&root, &name).unwrap();
        // The backup made before the restore contains the whole catalog.
        assert!(!root.join("library.db-wal").exists());
        let lib = Library::open(&root).unwrap();
        assert!(lib
            .backups()
            .iter()
            .any(|(n, _)| n.ends_with("-before-restore.db")));
    }

    /// A failed opening after the lock does not leave the folder counted as
    /// open: the restore does not stay refused.
    #[test]
    // Unix only: to make the opening fail the test renames the catalog while
    // an instance holds it open, which Windows does not allow.
    #[cfg(unix)]
    fn a_failed_open_does_not_keep_the_library_busy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        let name = {
            let lib = Library::open(&root).unwrap();
            lib.backup_catalog("manual")
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        // A live instance keeps the lock registered; the failing opening
        // (catalog replaced by a folder) takes it and releases it.
        let lib = Library::open(&root).unwrap();
        std::fs::rename(root.join("library.db"), root.join("library.db.x")).unwrap();
        std::fs::create_dir(root.join("library.db")).unwrap();
        assert!(Library::open(&root).is_err());
        std::fs::remove_dir(root.join("library.db")).unwrap();
        std::fs::rename(root.join("library.db.x"), root.join("library.db")).unwrap();
        assert_eq!(lib.lock.live.load(Ordering::SeqCst), 1);
        drop(lib);
        Library::restore_backup(&root, &name).unwrap();
    }

    /// The WAL counts as checkpointed only if missing or empty.
    #[test]
    fn wal_checkpoint_is_checked_before_removing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        let db = Db::open(&path).unwrap();
        db.meta_set("test", "1").unwrap();
        assert!(
            ensure_wal_checkpointed(&path).is_err(),
            "changes still only in the WAL"
        );
        db.checkpoint_truncate().unwrap();
        ensure_wal_checkpointed(&path).unwrap();
        drop(db);
        ensure_wal_checkpointed(&path).unwrap();
    }

    #[test]
    fn reopening_right_after_a_drop_never_finds_the_library_locked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        Library::open(&root).unwrap();
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let root = root.clone();
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        drop(Library::open(&root).expect("never \"in use\" by itself"));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        // Dead entries go away, live ones stay.
        let a = Library::open(&root).unwrap();
        let b = Library::open(&root).unwrap();
        drop(a);
        assert!(Arc::ptr_eq(
            &b.lock.0,
            &LibraryLock::acquire(&root).unwrap().0
        ));
    }

    #[test]
    fn invalid_hashes_never_become_cache_paths_outside_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("L.photoapp")).unwrap();
        for bad in ["", "a", "../../../x", "/etc/passwd"] {
            for p in [
                lib.thumb_path(bad),
                lib.small_thumb_path(bad),
                lib.preview_path(bad),
            ] {
                assert!(p.starts_with(lib.root.join("cache")), "{}", p.display());
                assert!(!p.components().any(|c| c == std::path::Component::ParentDir));
            }
        }
    }

    #[test]
    fn closing_the_session_records_changes_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        let lib = Library::open(&root).unwrap();
        lib.db().meta_set(META_CHANGED, "0").unwrap();
        lib.changes_mark
            .store(lib.db().total_changes(), Ordering::SeqCst);
        lib.db().create_album("A", None, false, 0, None).unwrap();
        lib.close_session();
        assert_eq!(
            lib.db().meta_get(META_SESSION).unwrap().as_deref(),
            Some("0")
        );
        assert_eq!(
            lib.db().meta_get(META_CHANGED).unwrap().as_deref(),
            Some("1")
        );
        // If "changed" is not written, the session stays open.
        lib.db().meta_set(META_SESSION, "1").unwrap();
        lib.db().meta_set(META_CHANGED, "0").unwrap();
        lib.db().execute_raw("CREATE TRIGGER no_changed BEFORE UPDATE ON meta WHEN NEW.key = 'changed_since_auto_backup' BEGIN SELECT RAISE(ABORT, 'no'); END").unwrap();
        lib.db().create_album("B", None, false, 0, None).unwrap();
        lib.close_session();
        assert_eq!(
            lib.db().meta_get(META_SESSION).unwrap().as_deref(),
            Some("1")
        );
        lib.db().execute_raw("DROP TRIGGER no_changed").unwrap();
    }

    /// The aside copies of a restore do not have the catalog's (old) date
    /// and, while the restore is running, no cleanup touches them; afterwards
    /// the old ones are removed.
    #[test]
    fn restore_aside_copies_survive_cleanup_while_restoring() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        drop(Library::open(&root).unwrap());
        let cat = root.join("library.db");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 3600);
        std::fs::File::options()
            .write(true)
            .open(&cat)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let backups = crate::db::backup_dir(&cat);
        std::fs::create_dir_all(&backups).unwrap();
        let aside = AsideCopy::make(&root, &backups).unwrap();
        let copy = backups.join(format!("library.db{}", crate::db::RESTORE_ASIDE_SUFFIX));
        let age = std::fs::metadata(&copy)
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap_or_default();
        assert!(age.as_secs() < 600, "current date, not the catalog's");
        // Even when aged, it stays while the restore is running.
        std::fs::File::options()
            .write(true)
            .open(&copy)
            .unwrap()
            .set_modified(old)
            .unwrap();
        crate::db::prune_backups(&backups);
        assert!(stale_temps_in(&backups, 1).is_empty());
        assert!(copy.exists());
        // Restore finished: the entry goes away with the copy.
        drop(aside);
        assert!(!copy.exists());
        assert!(!crate::db::restore_in_progress(&backups));
    }

    /// WAL of the current catalog that cannot be removed: the restore stops,
    /// the current catalog stays, the temps are removed and the generation
    /// does not advance.
    #[test]
    fn restore_stops_when_the_old_wal_cannot_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("library.db");
        std::fs::write(&path, b"current").unwrap();
        // A non-empty folder in place of the WAL: `remove_file` fails.
        std::fs::create_dir_all(root.join("library.db-wal/x")).unwrap();
        let tmp = root.join(RESTORE_TEMPS[0]);
        std::fs::write(&tmp, b"backup").unwrap();
        let before = catalog_generation(&root);
        assert!(install_restored(&root, &tmp, &path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"current");
        assert!(!tmp.exists());
        assert_eq!(catalog_generation(&root), before);
        // With the obstacle removed, it succeeds.
        std::fs::remove_dir_all(root.join("library.db-wal")).unwrap();
        std::fs::write(&tmp, b"backup").unwrap();
        install_restored(&root, &tmp, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"backup");
        assert_eq!(catalog_generation(&root), before + 1);
    }

    /// A restore refused because the folder is open does not hang even if
    /// the last instance closes in the meantime (the reference to the lock
    /// held by the restore becomes the last one).
    #[test]
    fn refused_restore_lock_never_deadlocks_with_a_closing_library() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        drop(Library::open(&root).unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        let r = root.clone();
        std::thread::spawn(move || {
            let r2 = r.clone();
            let opener = std::thread::spawn(move || {
                for _ in 0..150 {
                    // During a restore the opening is refused (busy).
                    if let Err(e) = Library::open(&r2) {
                        assert_eq!(e.to_string(), tr!(LibraryBusy), "{e:#}");
                    }
                }
            });
            for _ in 0..3000 {
                let _ = LibraryLock::acquire_unshared(&r);
            }
            opener.join().unwrap();
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(120))
            .expect("no deadlock on the lock list");
    }

    /// A damaged extension in the catalog does not end up in the temp file
    /// name of a compressed original.
    #[test]
    fn materialized_temps_get_a_clean_extension() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("L.photoapp")).unwrap();
        let data = vec![7u8; 64 * 1024];
        let b = lib.store.put_bytes(&data, "tif").unwrap();
        assert_ne!(b.codec, Codec::Raw, "a compressed original is needed");
        lib.db()
            .insert_blob(&b.hash, b.codec, b.orig_size, b.stored_size, true)
            .unwrap();
        for bad in ["../../x", "a/b", "tif\\..\\y", ""] {
            let m = lib.materialize(&b.hash, bad).unwrap();
            let name = m.path.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.ends_with(".bin"), "{bad:?} -> {name}");
            assert_eq!(m.path.parent(), Some(std::env::temp_dir().as_path()));
            assert_eq!(std::fs::read(&m.path).unwrap(), data);
        }
        let m = lib.materialize(&b.hash, "tif").unwrap();
        assert!(m.path.to_string_lossy().ends_with(".tif"));
    }

    /// Faces deleted while an analysis has the clustering outside the cache:
    /// they pile up and the analysis removes them; with neither analysis nor
    /// cache they stay nowhere.
    #[test]
    fn faces_forgotten_during_a_scan_reach_its_clusterer() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("L.photoapp")).unwrap();
        let a = vec![1.0f32, 0.0, 0.0];
        let b = vec![0.8f32, 0.6, 0.0];
        let gone = crate::db::RemovedFace {
            id: 4,
            person: Some(7),
            embedding: b.clone(),
        };
        // No analysis running, no cache: nothing to pile up.
        lib.forget_faces(std::slice::from_ref(&gone));
        assert!(lib.forget_pending().is_none());
        // Analysis running (clustering taken from the cache).
        *lib.forget_pending() = Some(Vec::new());
        lib.forget_faces(std::slice::from_ref(&gone));
        assert_eq!(lib.forget_pending().as_ref().map(Vec::len), Some(1));
        let sum: Vec<f32> = a.iter().zip(&b).map(|(x, y)| x + y).collect();
        let mut cl = faces::Clusterer::new(vec![(7, sum)], faces::SAME_PERSON, 9);
        lib.drain_forgotten(&mut cl, None);
        assert_eq!(lib.forget_pending().as_ref().map(Vec::len), Some(0));
        let c = cl.person_center(7).unwrap();
        assert!(c.iter().zip(&a).all(|(x, y)| (x - y).abs() < 1e-5), "{c:?}");
        // End of the analysis: the guard stops piling up.
        drop(PendingForgetGuard(&lib));
        assert!(lib.forget_pending().is_none());
    }

    /// Restoring the older of two backups of a family: the backup made during
    /// the restore (before-restore, or damaged if the current
    /// catalog does not open) does not delete it before it is copied.
    #[test]
    fn restoring_the_oldest_backup_of_a_family_works() {
        for (label, break_current) in [("before-restore", false), ("damaged", true)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("L.photoapp");
            let lib = Library::open(&root).unwrap();
            let made = lib.backup_catalog("manual").unwrap();
            lib.close();
            drop(lib);
            let backups = made.parent().unwrap().to_path_buf();
            let oldest = format!("library-20200101-000000-{label}.db");
            let newer = format!("library-20200102-000000-{label}.db");
            for n in [&oldest, &newer] {
                std::fs::copy(&made, backups.join(n)).unwrap();
            }
            if break_current {
                for ext in ["-wal", "-shm"] {
                    let _ = std::fs::remove_file(root.join(format!("library.db{ext}")));
                }
                std::fs::write(root.join("library.db"), b"not a catalog").unwrap();
            }
            Library::restore_backup(&root, &oldest).unwrap_or_else(|e| panic!("{label}: {e:#}"));
            assert!(Db::open_reader(&root.join("library.db"))
                .unwrap()
                .stats()
                .is_ok());
            assert!(!root.join(RESTORE_TEMPS[0]).exists());
        }
    }

    #[test]
    fn stale_temps_are_found_only_when_old() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir_all(d.join("ab")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
        let mk = |p: PathBuf, aged: bool| {
            std::fs::write(&p, b"x").unwrap();
            if aged {
                std::fs::File::options()
                    .write(true)
                    .open(&p)
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            }
            p
        };
        let a = mk(d.join(".tmpAAA"), true);
        let b = mk(d.join("ab/.tmpBBB"), true);
        mk(d.join("ab/.tmpNEW"), false);
        mk(d.join("ab/normal.jpg"), true);
        let c = mk(d.join(".library-20240101-000000-x.tmp"), true);
        let mut found = stale_temps_in(d, 2);
        found.sort();
        let mut want = vec![a, b, c];
        want.sort();
        assert_eq!(found, want);
        assert_eq!(remove_all(found, &|| false).0, 3);
    }

    /// The file of an original is deleted only if nobody uses it: neither a
    /// row of `blobs`, nor an item (as original or as edit).
    #[test]
    fn originals_are_deleted_only_when_nothing_uses_them() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("L.photoapp")).unwrap();
        let put = |c: char| {
            let h = c.to_string().repeat(64);
            let p = lib.store.path_for(&h);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
            (h, p)
        };
        let (registered, p1) = put('a');
        let (edit, p2) = put('b');
        let (free, p3) = put('c');
        {
            let db = lib.db();
            // For the test only: an edit without a row in `blobs`, to check
            // the reference from `edited_hash` on its own.
            db.execute_raw("PRAGMA foreign_keys = OFF").unwrap();
            db.execute_raw(&format!(
                "INSERT INTO blobs(hash, codec, orig_size, stored_size) VALUES ('{registered}', 'raw', 1, 1)"
            ))
            .unwrap();
            db.execute_raw(&format!(
                "INSERT INTO assets(hash, kind, filename, ext, taken_at, imported_at, edited_hash)
                 VALUES ('{registered}', 'image', 'a.jpg', 'jpg', 0, 0, '{edit}')"
            ))
            .unwrap();
        }
        let gate = lib.store_exclusive();
        for (h, p) in [(&registered, &p1), (&edit, &p2)] {
            assert_eq!(
                lib.delete_blob_if_unreferenced(&gate, h).unwrap(),
                BlobDelete::Referenced
            );
            assert!(p.exists());
        }
        assert_eq!(
            lib.delete_blob_if_unreferenced(&gate, &free).unwrap(),
            BlobDelete::Deleted
        );
        assert!(!p3.exists());
        assert_eq!(
            lib.delete_blob_if_unreferenced(&gate, &free).unwrap(),
            BlobDelete::Missing
        );
        assert_eq!(
            lib.delete_blob_if_unreferenced(&gate, "../x").unwrap(),
            BlobDelete::InvalidHash
        );
    }

    /// Corrupt only for content that does not match or an invalid stream;
    /// memory, decoder creation, internal errors and any unrecognized error
    /// leave the original unreadable (kept).
    #[test]
    fn only_content_errors_make_an_original_corrupt() {
        use std::io::{Error, ErrorKind};
        let io =
            |k: ErrorKind, m: &str| -> Result<bool> { Err(Error::new(k, m.to_string()).into()) };
        assert_eq!(classify_check(Ok(true)), BlobCheck::Ok);
        assert_eq!(classify_check(Ok(false)), BlobCheck::Corrupt);
        for content in [
            io(ErrorKind::Other, "Data corruption detected"),
            io(ErrorKind::Other, "Unknown frame descriptor"),
            io(ErrorKind::UnexpectedEof, "incomplete frame"),
            Err(crate::store::ContentError("jxl: invalid".into()).into()),
        ] {
            assert_eq!(classify_check(content), BlobCheck::Corrupt);
        }
        for other in [
            io(ErrorKind::Other, "Allocation error : not enough memory"),
            io(
                ErrorKind::Other,
                "Frame requires too much memory for decoding",
            ),
            io(ErrorKind::OutOfMemory, "memory"),
            Err(anyhow!("jxl: Cannot create a decoder")),
            Err(anyhow!("internal error")),
            Err(Error::from_raw_os_error(5).into()),
        ] {
            assert!(
                matches!(classify_check(other), BlobCheck::Unreadable(_)),
                "unreadable, never corrupt"
            );
        }
        // An invalid JPEG XL is corrupt; so is a truncated zstd stream.
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let h = "d".repeat(64);
        let p = store.path_for(&h);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"not a jxl").unwrap();
        assert_eq!(check_blob(&store, &h, Codec::JxlJpeg), BlobCheck::Corrupt);
        let z = zstd::stream::encode_all(&vec![7u8; 100_000][..], 3).unwrap();
        std::fs::write(&p, &z[..z.len() / 2]).unwrap();
        assert_eq!(check_blob(&store, &h, Codec::Zstd), BlobCheck::Corrupt);
    }

    /// Clustering rebuilt from the catalog: a deleted face that is not in the
    /// snapshot read (already excluded) is not subtracted again; one that is
    /// there is removed.
    #[test]
    fn rebuilt_clusterer_forgets_only_faces_it_contains() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("L.photoapp")).unwrap();
        let a = vec![1.0f32, 0.0, 0.0];
        let b = vec![0.8f32, 0.6, 0.0];
        let rf = |id, v: &Vec<f32>| crate::db::RemovedFace {
            id,
            person: Some(7),
            embedding: v.clone(),
        };
        let sum: Vec<f32> = a.iter().zip(&b).map(|(x, y)| x + y).collect();
        let mut cl = faces::Clusterer::new(vec![(7, sum)], faces::SAME_PERSON, 9);
        let known: std::collections::HashSet<i64> = [1, 4].into();
        *lib.forget_pending() = Some(vec![rf(4, &b), rf(99, &a)]);
        lib.drain_forgotten(&mut cl, Some(&known));
        assert_eq!(lib.forget_pending().as_ref().map(Vec::len), Some(0));
        // Only `b` (face 4) removed: the center is that of `a`.
        let c = cl.person_center(7).unwrap();
        assert!(c.iter().zip(&a).all(|(x, y)| (x - y).abs() < 1e-5), "{c:?}");
        // The rebuild from the catalog applies what arrived before the end,
        // filtered: with an empty catalog nothing is left.
        *lib.forget_pending() = Some(vec![rf(5, &a)]);
        let (_, ids) = lib.rebuild_clusterer().unwrap();
        assert!(ids.is_empty());
        assert_eq!(lib.forget_pending().as_ref().map(Vec::len), Some(0));
        *lib.forget_pending() = None;
    }

    /// During a restore (lock held exclusively) no opening of the same folder
    /// gets through; once finished, it reopens.
    #[test]
    fn opening_is_refused_while_a_restore_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        drop(Library::open(&root).unwrap());
        let restore = LibraryLock::acquire_unshared(&root).unwrap();
        let e = Library::open(&root).map(|_| ()).unwrap_err();
        assert_eq!(e.to_string(), tr!(LibraryBusy));
        assert!(LibraryLock::acquire(&root).is_err());
        assert!(
            LibraryLock::acquire_unshared(&root).is_err(),
            "one restore at a time"
        );
        // A closed but still alive instance keeps the catalog open: the
        // restore does not get in until it goes away.
        drop(restore);
        let lib = Library::open(&root).unwrap();
        lib.close();
        assert!(LibraryLock::acquire_unshared(&root).is_err());
        let shared = Arc::clone(&lib.lock.0);
        drop(lib);
        let restore = LibraryLock::acquire_unshared(&root).unwrap();
        assert!(LibraryLock::acquire(&root).is_err());
        drop(restore);
        assert!(Arc::ptr_eq(
            &shared,
            &LibraryLock::acquire(&root).unwrap().0
        ));
    }

    /// Without file system locks: the lock file is not emptied if the folder
    /// has already been reopened by another live entry.
    #[test]
    fn a_dropped_lock_never_clears_the_file_of_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.lock");
        std::fs::write(&path, b"123\nthis\n").unwrap();
        let key = dir.path().join("test-key");
        let open = || std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let (old, new) = {
            let mut reg = LOCKS.lock().unwrap();
            let old = LibraryLock::register(&mut reg, key.clone(), None, Some(open()), None);
            let new = LibraryLock::register(&mut reg, key.clone(), None, Some(open()), None);
            (old, new)
        };
        drop(old);
        assert!(
            std::fs::metadata(&path).unwrap().len() > 0,
            "the new one holds it"
        );
        drop(new);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            0,
            "the last one empties it"
        );
    }

    /// A clean close leaves neither `-wal` nor `-shm`: the last connection
    /// closed is the write one.
    #[test]
    fn a_clean_close_leaves_no_wal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        let lib = Library::open(&root).unwrap();
        lib.db().meta_set("test", "1").unwrap();
        let _ = lib.reader().cache_gen().unwrap();
        drop(lib);
        for ext in ["-wal", "-shm"] {
            assert!(
                !root.join(format!("library.db{ext}")).exists(),
                "library.db{ext} left over"
            );
        }
    }
}
