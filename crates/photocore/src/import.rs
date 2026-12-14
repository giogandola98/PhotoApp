//! Import pipeline: hash + verified compression + metadata + thumbnail in
//! parallel, written to the catalog in chunks inside a transaction.

use crate::db::NewAsset;
use crate::library::{check_blob, short_hash, BlobCheck, BlobDelete, Library};
use crate::meta::{self, Kind};
use crate::store::Damage;
use crate::thumbs;
use crate::tr;
use anyhow::{anyhow, Result};
use chrono::TimeZone;
use rayon::prelude::*;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// File to import, with optional metadata that take precedence over those
/// read from the file (e.g. the ones taken from the Apple Photos catalog).
#[derive(Debug, Clone, Default)]
pub struct ImportItem {
    pub path: PathBuf,
    pub source: Option<(String, String)>, // (source, id within the source)
    pub filename: Option<String>,
    /// Capture date ("naive" local time) that overrides the EXIF one.
    pub taken_at: Option<i64>,
    /// Date to use only if the file has none of its own (EXIF/video).
    pub fallback_taken_at: Option<i64>,
    pub tz_offset: Option<i32>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub favorite: bool,
    pub hidden: bool,
    pub title: Option<String>,
    pub caption: Option<String>,
    /// The source already knows it is a screenshot (Apple Photos).
    pub screenshot: bool,
    /// File size, if already read while preparing the list (avoids a
    /// second metadata read in the space check).
    pub size: Option<u64>,
}

/// Options of an import.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImportOptions {
    /// Skips the free space check (the user chose "Import anyway": the
    /// estimate also counts duplicates and does not see APFS purgeable
    /// space; or orphan recovery, already on disk).
    pub skip_space_check: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Progress {
    pub phase: String,
    pub total: usize,
    pub done: usize,
    pub imported: usize,
    pub duplicates: usize,
    pub failed: usize,
    /// Items permanently deleted in the past, hence not reimported.
    pub skipped: usize,
    /// Items already in the library but in the trash, brought back into
    /// the library by the import (otherwise emptying the trash would
    /// delete them).
    pub restored: usize,
    /// Orphan recovery: files of unrecognized type, left where they are
    /// (also counted in `failed`).
    pub unrecognized: usize,
    /// Originals already in the library but missing or damaged on disk,
    /// rewritten from the source of this import.
    pub repaired: usize,
    /// Folders that could not be read (permissions, disk): how many.
    pub unreadable: usize,
    /// Their messages (the first ones), for the UI.
    pub unreadable_dirs: Vec<String>,
    pub bytes_in: u64,
    pub bytes_stored: u64,
    pub current: String,
    /// The first errors (those shown in the UI during the import).
    pub errors: Vec<String>,
    /// All errors, for the log file.
    #[serde(skip)]
    pub all_errors: Vec<String>,
    /// Log file written at the end of the import, if there were errors.
    pub log_file: Option<String>,
    /// The import was interrupted by the user (what was done stays).
    pub cancelled: bool,
    /// Names of the files that, read back after the import, do not match
    /// what was imported. If not empty the "prima-dell-import" backup is
    /// kept.
    pub unverified: Vec<String>,
    /// Warnings about the import as a whole, not about one file (backup not
    /// made, catalog not made durable, log not written…): the UI always
    /// shows them. They also go into the log.
    pub warnings: Vec<String>,
    /// Originals written by this import: they are the only ones to check
    /// again at the end.
    #[serde(skip)]
    pub written: Vec<Written>,
}

impl Progress {
    /// Counts a failed item and records its message.
    pub fn fail(&mut self, msg: String) {
        self.failed += 1;
        self.error(msg);
    }

    /// Records an error message (all of them in the log, the first ones
    /// also in the UI).
    pub(crate) fn error(&mut self, msg: String) {
        if self.errors.len() < 200 {
            self.errors.push(msg.clone());
        }
        self.log_only(msg);
    }

    /// Message for the log only (e.g. unreadable folders, which the UI
    /// shows separately and are not files that failed to import).
    pub(crate) fn log_only(&mut self, msg: String) {
        if self.all_errors.len() < 100_000 {
            self.all_errors.push(msg);
        }
    }

    /// Warning about the import as a whole (see `warnings`), also in the log.
    pub(crate) fn warn(&mut self, msg: String) {
        log::warn!("import: {msg}");
        if self.warnings.len() < 50 {
            self.warnings.push(msg.clone());
        }
        self.log_only(msg);
    }
}

/// An original written by an import, with what is needed to check it again
/// and, if it does not match, rewrite it from the source or undo its import.
#[derive(Debug, Clone)]
pub struct Written {
    pub hash: String,
    pub codec: crate::store::Codec,
    /// File it was imported from.
    pub source: PathBuf,
    pub ext: String,
    /// Copied by streaming (videos, large files).
    pub streaming: bool,
    /// The item was created by this import (it was not already in the
    /// catalog).
    pub new_asset: bool,
    pub orig_size: u64,
    pub stored_size: u64,
}

/// Label of the catalog backup made before an import (name of the files
/// on disk: must not change). Not made for an empty catalog nor for a small
/// import after a recent automatic backup (see [`ImportGuard::begin`]).
pub const BACKUP_BEFORE_IMPORT: &str = "prima-dell-import";

/// Small imports (files) for which the recent automatic backup suffices.
pub const SMALL_IMPORT: usize = 20;

/// Import as a safe transaction: first a catalog backup, at the end the
/// read-back of the written originals. If everything matches the backup is
/// deleted; otherwise it stays (with the names of the files to check). If
/// the import stops with an error the read-back happens anyway (see
/// [`finish_failed`](Self::finish_failed)) and the backup stays. "Stays"
/// holds as long as backup pruning allows: only the 2 most recent of this
/// kind are kept (`db::BACKUPS_KEPT_PER_LABEL`). There may be no backup at
/// all: empty catalog, small import after a recent automatic backup, not
/// enough space with "Import anyway" (see [`begin`](Self::begin)).
pub struct ImportGuard {
    backup: Backup,
    /// Highest id already assigned at the start of the import: items with a
    /// higher id were created by this import (see `Db::forget_failed_import`).
    start_id: i64,
}

/// Catalog backup before the import: made, or why not.
enum Backup {
    Made(PathBuf),
    /// Empty catalog: nothing to protect.
    EmptyCatalog,
    /// Small import with a recent automatic backup.
    RecentAuto,
    /// Not enough space and the user chose "Import anyway".
    NoSpace,
}

impl ImportGuard {
    /// `items`: how many files are about to be imported. An empty catalog
    /// has nothing to protect: no backup. For a small import (up to
    /// [`SMALL_IMPORT`]) with an automatic backup from the last 24 hours and
    /// a catalog unchanged since then, the catalog copy (which takes seconds
    /// on large libraries) is skipped: the automatic backup counts as the
    /// pre-import copy. Like [`begin_with`](Self::begin_with) with the
    /// default options and no progress.
    pub fn begin(lib: &Library, items: usize) -> Result<Self> {
        Self::begin_with(
            lib,
            items,
            ImportOptions::default(),
            &mut Progress::default(),
            &mut |_| {},
        )
    }

    /// Like [`begin`](Self::begin). During the copy (which may also wait
    /// for a running automatic backup) the progress phase is "Catalog
    /// backup". If there is not enough space for the copy the error has the
    /// `NoSpace` kind (the UI offers "Import anyway"); with
    /// `skip_space_check` the import goes on without a backup, with a
    /// warning.
    pub fn begin_with(
        lib: &Library,
        items: usize,
        opts: ImportOptions,
        p: &mut Progress,
        on_progress: &mut dyn FnMut(&Progress),
    ) -> Result<Self> {
        let (start_id, empty) = {
            let db = lib.reader();
            (db.last_asset_id()?, db.is_empty()?)
        };
        let backup = if empty {
            Backup::EmptyCatalog
        } else if items <= SMALL_IMPORT && lib.recent_auto_backup() {
            Backup::RecentAuto
        } else {
            let phase = std::mem::replace(&mut p.phase, tr!(PhaseBackup).into());
            on_progress(p);
            // Own connection (UI reads do not wait for the copy), one
            // backup at a time.
            let made = lib.backup_catalog(BACKUP_BEFORE_IMPORT);
            p.phase = phase;
            match made {
                Ok(b) => Backup::Made(b),
                Err(e)
                    if opts.skip_space_check
                        && crate::error::kind_of(&e) == Some(crate::error::ErrorKind::NoSpace) =>
                {
                    p.warn(tr!(ImportWithoutBackup, error = format!("{e:#}")));
                    Backup::NoSpace
                }
                Err(e) => return Err(e),
            }
        };
        Ok(Self { backup, start_id })
    }

    /// Message for an original that does not match, depending on whether
    /// the pre-import backup exists (and if not, why).
    fn verify_failed(&self, name: &str) -> String {
        match self.backup {
            Backup::Made(_) => tr!(ImportVerifyFailed, name = name),
            Backup::RecentAuto => tr!(ImportVerifyFailedNoBackup, name = name),
            Backup::EmptyCatalog => tr!(ImportVerifyFailedEmptyCatalog, name = name),
            Backup::NoSpace => tr!(ImportVerifyFailedNoSpace, name = name),
        }
    }

    /// Like [`finish`](Self::finish) after an import stopped by an error:
    /// the originals already written are checked anyway, and the pre-import
    /// backup stays in any case.
    pub fn finish_failed(
        self,
        lib: &Library,
        p: &mut Progress,
        on_progress: &mut dyn FnMut(&Progress),
    ) {
        self.finish_inner(lib, p, on_progress, true);
    }

    /// Checks the written originals again. A disk error during the read-back
    /// is not damaged content: the file stays, marked unreadable. One that
    /// does not match is rewritten from the source file; if that is not
    /// possible (source gone or changed) and the item was created by this
    /// import, the item is removed from the catalog and then the damaged
    /// file is deleted (or, if that fails, retried at the next open): the
    /// file shows up among the failed ones and a new import retries it. The
    /// file of an item that already existed is never deleted: it stays
    /// marked damaged. The catalog is made durable on disk (if that fails,
    /// the progress says so); if everything matches the backup is deleted,
    /// otherwise it stays.
    pub fn finish(self, lib: &Library, p: &mut Progress, on_progress: &mut dyn FnMut(&Progress)) {
        self.finish_inner(lib, p, on_progress, false);
    }

    fn finish_inner(
        self,
        lib: &Library,
        p: &mut Progress,
        on_progress: &mut dyn FnMut(&Progress),
        keep_backup: bool,
    ) {
        if !p.written.is_empty() {
            p.phase = tr!(PhaseVerifying).into();
            on_progress(p);
        }
        let written = std::mem::take(&mut p.written);
        // Verify with the codec the catalog records for that hash (another
        // item of the same chunk may have stored the same content with
        // another codec). An original no longer in the catalog (permanently
        // deleted in the meantime) is not checked.
        let bad: Vec<(&Written, BlobCheck)> = written
            .par_iter()
            .filter_map(|w| match catalog_check(lib, &w.hash) {
                Some(c) if c != BlobCheck::Ok => Some((w, c)),
                _ => None,
            })
            .collect();
        let mut unverified = Vec::new();
        let now = chrono::Utc::now().timestamp();
        // A mark that was not recorded is reported in the progress: the next
        // verification will find it again, but the user must know now.
        let mark = |p: &mut Progress, hash: &str, name: &str, kind: Damage| {
            if let Err(e) = lib
                .db()
                .record_verify(&[(hash.to_string(), kind)], &[], now)
            {
                log::warn!("original {hash}: damage mark not recorded: {e:#}");
                p.warn(tr!(ImportMarkFailed, name = name, error = format!("{e:#}")));
            }
        };
        for (w, check) in bad {
            let name = lib
                .reader()
                .name_for_hash(&w.hash)
                .unwrap_or_else(|_| short_hash(&w.hash));
            // No purge while the file is rewritten (the deletion then takes
            // the store exclusively, see `remove_forgotten_blob`).
            let gate = lib.import_guard();
            if let BlobCheck::Unreadable(err) = &check {
                log::warn!("{name}: original unreadable at end of import (kept): {err}");
                mark(p, &w.hash, &name, Damage::Unreadable);
                p.error(tr!(ImportVerifyUnreadable, name = name));
                unverified.push(name);
                continue;
            }
            let why = match heal(lib, w) {
                Heal::Done => {
                    log::warn!(
                        "{name}: original damaged on read-back, rewritten from the source"
                    );
                    continue;
                }
                Heal::Kept(why) => {
                    // The rewritten file exists: it is not deleted. The
                    // catalog may not know it; the next verification will
                    // tell.
                    log::warn!("{name}: original rewritten but not recorded: {why}");
                    mark(p, &w.hash, &name, Damage::Corrupt);
                    p.error(self.verify_failed(&name));
                    unverified.push(name);
                    continue;
                }
                Heal::Failed(why) => why,
            };
            log::warn!(
                "{name}: original {} damaged and not rewritten from the source: {why}",
                w.hash
            );
            let msg = if w.new_asset {
                // Take the result before the match: the catalog lock must
                // not stay held while the deletion to retry is recorded.
                let forgotten = lib.db().forget_failed_import(&w.hash, self.start_id);
                match forgotten {
                    Ok(faces) => {
                        lib.forget_faces(&faces);
                        // First the catalog without the item, durable on
                        // disk, then the file: an interruption never leaves
                        // a catalog entry without its original.
                        // Here too the result before the match: the catalog
                        // lock does not stay held during the deletion.
                        let durable = lib.db().make_durable(&lib.root.join("library.db"));
                        match durable {
                            Ok(()) => {
                                // Content still used by an item that
                                // already existed: the file stays. Mark it
                                // only if, read back now, it is still
                                // damaged (another import may have
                                // rewritten it intact).
                                if remove_forgotten_blob(lib, gate, &w.hash)
                                    && catalog_check(lib, &w.hash)
                                        .is_some_and(|c| c != BlobCheck::Ok)
                                {
                                    mark(p, &w.hash, &name, Damage::Corrupt);
                                }
                            }
                            Err(e) => {
                                log::warn!(
                                    "{name}: catalog not made durable, the file stays (orphan): {e:#}"
                                );
                            }
                        }
                        p.imported = p.imported.saturating_sub(1);
                        p.bytes_in = p.bytes_in.saturating_sub(w.orig_size);
                        p.bytes_stored = p.bytes_stored.saturating_sub(w.stored_size);
                        p.failed += 1;
                        tr!(ImportVerifyRemoved, name = name, reason = why)
                    }
                    Err(e) => {
                        // Still in the catalog: the file stays, marked.
                        log::warn!("{name}: item not removed from the catalog: {e:#}");
                        mark(p, &w.hash, &name, Damage::Corrupt);
                        self.verify_failed(&name)
                    }
                }
            } else {
                // Original of an item that already existed: never deleted.
                mark(p, &w.hash, &name, Damage::Corrupt);
                self.verify_failed(&name)
            };
            p.error(msg);
            unverified.push(name);
        }
        unverified.sort();
        let durable = lib.db().make_durable(&lib.root.join("library.db"));
        if let Err(e) = &durable {
            p.warn(tr!(CatalogNotDurable, error = format!("{e:#}")));
        }
        if unverified.is_empty() && durable.is_ok() && !keep_backup {
            if let Backup::Made(b) = &self.backup {
                match std::fs::remove_file(b) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => log::warn!(
                        "{}: pre-import backup not deleted: {e}",
                        b.display()
                    ),
                }
            }
        }
        p.unverified = unverified;
    }
}

/// Already imported original as the catalog describes it. A row that cannot
/// be read (unknown codec, written by a newer version, or damaged) must not
/// stop the whole import: the item is treated as one to rewrite, which is
/// always safe (the rewrite is verified).
fn known_or_reprocess(db: &crate::db::Db, hash: &str) -> Option<crate::store::KnownBlob> {
    db.blob_known(hash).unwrap_or_else(|e| {
        log::warn!("original {hash}: catalog row unreadable, rewriting: {e:#}");
        None
    })
}

/// Reads an original back with the codec the catalog records for its hash.
/// `None` if the catalog no longer knows it (deleted) or cannot be read:
/// nothing to check or mark.
fn catalog_check(lib: &Library, hash: &str) -> Option<BlobCheck> {
    let known = match lib.reader().blob_known(hash) {
        Ok(k) => k?,
        Err(e) => {
            log::warn!("original {hash}: catalog unreadable, check skipped: {e:#}");
            return None;
        }
    };
    Some(check_blob(&lib.store, hash, known.codec))
}

/// Deletes the file of an original just removed from the catalog, only if
/// nobody uses it anymore (see `Library::delete_blob_if_unreferenced`); if
/// that fails (Windows: file open) it is remembered for the next open.
/// Releases the shared import guard (`shared`) and takes the store
/// exclusively: another import halfway through a chunk may have just found
/// this file again without having recorded it yet. True if the file stays
/// because the catalog still uses it (or could not be read).
fn remove_forgotten_blob(
    lib: &Library,
    shared: std::sync::RwLockReadGuard<'_, ()>,
    hash: &str,
) -> bool {
    drop(shared);
    let gate = lib.store_exclusive();
    match lib.delete_blob_if_unreferenced(&gate, hash) {
        Ok(BlobDelete::Referenced) => {
            log::warn!("original {hash}: still used by an item, the file stays");
            true
        }
        Ok(_) => false,
        Err(e) => {
            log::warn!("original {hash}: catalog unreadable, the file stays: {e:#}");
            true
        }
    }
}

/// Outcome of rewriting an original from the source.
enum Heal {
    /// Rewritten, read back and recorded.
    Done,
    /// The file on disk must not be deleted (rewritten but not recorded or
    /// not made durable, or unreadable because of a disk error).
    Kept(String),
    /// The source no longer has that content or cannot be read: nothing
    /// to do. With the reason, for the log and the message to the user.
    Failed(String),
}

/// Rewrites from the source an original that failed verification.
fn heal(lib: &Library, w: &Written) -> Heal {
    let b = match lib
        .store
        .rewrite_from(&w.source, &w.ext, &w.hash, w.streaming)
    {
        Ok(Some(b)) => b,
        Ok(None) => return Heal::Failed(tr!(SourceChanged).into()),
        Err(e) => {
            log::warn!(
                "original {}: rewrite from the source failed: {e:#}",
                w.hash
            );
            return Heal::Failed(format!("{e:#}"));
        }
    };
    match check_blob(&lib.store, &w.hash, b.codec) {
        BlobCheck::Ok => {}
        BlobCheck::Unreadable(e) => return Heal::Kept(e),
        BlobCheck::Corrupt => return Heal::Failed(tr!(RewriteStillDamaged).into()),
    }
    if let Err(e) = lib.store.durability_barrier(&w.hash) {
        return Heal::Kept(format!("{e:#}"));
    }
    match lib
        .db()
        .insert_blob(&w.hash, b.codec, b.orig_size, b.stored_size, true)
    {
        Ok(()) => Heal::Done,
        Err(e) => Heal::Kept(format!("{e:#}")),
    }
}

/// Writes the full list of errors to `logs/import-<date>.txt` in the
/// library. Returns the path, or `None` if there are no errors or the log
/// could not be written (a warning in the progress says so).
pub fn write_log(lib: &Library, p: &mut Progress, source: &str) -> Option<String> {
    if p.all_errors.is_empty() {
        return None;
    }
    match write_log_inner(lib, p, source) {
        Ok(s) => {
            p.log_file = Some(s.clone());
            Some(s)
        }
        Err(e) => {
            p.warn(tr!(ImportLogNotWritten, error = e));
            None
        }
    }
}

fn write_log_inner(lib: &Library, p: &Progress, source: &str) -> std::io::Result<String> {
    let dir = lib.root.join("logs");
    crate::logging::create_private_dir(&dir)?;
    let now = chrono::Local::now();
    let path = dir.join(format!("import-{}.txt", now.format("%Y%m%d-%H%M%S")));
    let mut text = tr!(
        LogHeader,
        version = env!("CARGO_PKG_VERSION"),
        date = now.format(tr!(LogDateFormat)),
        source = crate::logging::escape_controls(source),
        imported = p.imported,
        duplicates = p.duplicates,
        restored = p.restored,
        skipped = p.skipped,
        failed = p.failed,
        repaired = p.repaired,
    );
    // One line per error: file names and messages without newlines or
    // characters that disguise the text (see `escape_controls`).
    for e in &p.all_errors {
        text.push_str(&crate::logging::escape_controls(e));
        text.push('\n');
    }
    crate::logging::write_private(&path, text.as_bytes())?;
    // Keep the last 50 logs.
    let mut logs: Vec<_> = std::fs::read_dir(&dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("import-"))
        })
        .collect();
    logs.sort();
    while logs.len() > 50 {
        let _ = std::fs::remove_file(logs.remove(0));
    }
    Ok(path.display().to_string())
}

/// State of an item before the import.
enum Slot {
    New,
    Known(i64),
    Deleted,
}

/// Outcome for each item: asset id (new or already existing).
pub type ImportResult = Vec<Option<i64>>;

/// Above this threshold the file is copied by streaming instead of read into memory.
const STREAM_THRESHOLD: u64 = 256 * 1024 * 1024;
const CHUNK: usize = 48;

/// Maximum memory used together by files read whole during the import.
const MEMORY_BUDGET: u64 = 1536 * 1024 * 1024;

/// Memory reservation: waits until there is room in the shared budget.
/// A file larger than the budget still goes through, but alone.
struct MemoryBudget(u64);

static IN_USE: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
static FREED: std::sync::Condvar = std::sync::Condvar::new();

impl MemoryBudget {
    fn acquire(bytes: u64) -> Self {
        let mut used = IN_USE.lock().unwrap_or_else(|e| e.into_inner());
        while *used > 0 && *used + bytes > MEMORY_BUDGET {
            used = FREED.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += bytes;
        Self(bytes)
    }
}

impl Drop for MemoryBudget {
    fn drop(&mut self) {
        let mut used = IN_USE.lock().unwrap_or_else(|e| e.into_inner());
        *used -= self.0;
        FREED.notify_all();
    }
}

struct Processed {
    blob: crate::store::StoredBlob,
    asset: NewAsset,
    ext: String,
    streaming: bool,
    /// Capture date and time zone read from the file metadata (no
    /// fallbacks), for Live Photo pairing.
    meta_time: ShotTime,
}

/// Capture date (local time) and time zone (seconds from UTC) read from a
/// file's metadata.
type ShotTime = (Option<i64>, Option<i32>);

fn process(lib: &Library, item: &ImportItem) -> Result<Processed> {
    let path = &item.path;
    let kind = meta::classify(path).ok_or_else(|| anyhow::anyhow!(tr!(UnsupportedFormat)))?;
    let ext = meta::normalized_ext(path).unwrap_or_default();
    let size = std::fs::metadata(path)?.len();

    // Content already in the library (e.g. the same photo from another
    // source): the codec is read from the catalog instead of decoding the
    // blob.
    let known = |h: &str| lib.reader().blob_known(h).ok().flatten();
    let streaming = kind == Kind::Video || size > STREAM_THRESHOLD;
    let blob = if streaming {
        lib.store.put_file_streaming_known(path, &known)?
    } else {
        // The whole file plus the compression buffers: with many large
        // files (TIFF, PSD) in parallel memory must be rationed.
        let _budget = MemoryBudget::acquire(size.saturating_mul(3));
        let data = std::fs::read(path)?;
        lib.store.put_bytes_known(&data, &ext, &known)?
    };

    // An odd file must not make the import fail through a panic in the
    // metadata reader or the thumbnail decoder.
    let m = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| meta::read(path, kind)))
        .unwrap_or_default();
    let mtime = std::fs::metadata(path)
        .and_then(|md| md.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        // The catalog uses "naive" local time (like EXIF): convert.
        .map(|t| {
            t + chrono::Local
                .offset_from_utc_datetime(
                    &chrono::DateTime::from_timestamp(t, 0)
                        .unwrap_or_default()
                        .naive_utc(),
                )
                .local_minus_utc() as i64
        })
        .unwrap_or(0);

    // Thumbnails right away (normal and small together), from the source
    // file: avoids a decompression later. The orientation is already known:
    // the EXIF is not read again.
    let thumb = lib.thumb_path(&blob.hash);
    let small = lib.small_thumb_path(&blob.hash);
    if !thumbs::usable(&thumb) || !thumbs::usable(&small) {
        let orientation = Some(m.orientation.unwrap_or(1));
        let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            thumbs::render(path, kind, &ext, orientation, thumbs::THUMB_SIZE)
        }))
        .unwrap_or_else(|_| Err(anyhow!(tr!(InternalError))));
        match rendered {
            Ok(img) => {
                let _ = thumbs::save_thumb_pair(&img, &thumb, &small);
            }
            Err(e) => {
                log::warn!("thumbnail {}: {e}", path.display());
                thumbs::mark_failed(&thumb);
            }
        }
    }

    let meta_time = (m.taken_at, m.tz_offset);
    let filename = item
        .filename
        .clone()
        .or_else(|| path.file_name().map(|f| f.to_string_lossy().into_owned()))
        .unwrap_or_default();

    let screenshot = kind == Kind::Image
        && (item.screenshot
            || crate::db::looks_like_screenshot(
                &filename,
                &ext,
                m.make.as_deref(),
                m.user_comment.as_deref(),
            ));
    let asset = NewAsset {
        hash: blob.hash.clone(),
        kind: kind.as_str().into(),
        filename,
        ext: ext.clone(),
        width: m.width,
        height: m.height,
        orientation: m.orientation,
        taken_at: item
            .taken_at
            .or(meta_time.0)
            .or(item.fallback_taken_at)
            .unwrap_or(mtime),
        tz_offset: item.tz_offset.or(m.tz_offset),
        lat: item.lat.or(m.lat),
        lon: item.lon.or(m.lon),
        screenshot,
        make: m.make,
        model: m.model,
        lens: m.lens,
        duration_ms: m.duration_ms,
        iso: m.iso,
        exposure: m.exposure,
        fnumber: m.fnumber,
        focal: m.focal,
        favorite: item.favorite,
        hidden: item.hidden,
        title: item.title.clone(),
        caption: item.caption.clone(),
    };
    Ok(Processed {
        blob,
        asset,
        ext,
        streaming,
        meta_time,
    })
}

/// Imports a list of files. `on_progress` is called after each chunk.
pub fn import_items(
    lib: &Library,
    items: &[ImportItem],
    cancel: &AtomicBool,
    progress: &mut Progress,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<ImportResult> {
    Ok(import_items_dated(lib, items, cancel, progress, on_progress)?.0)
}

/// Like [`import_items`], plus the capture date read from the metadata of
/// each processed file (`None` for those not read: already present,
/// skipped, failed).
fn import_items_dated(
    lib: &Library,
    items: &[ImportItem],
    cancel: &AtomicBool,
    progress: &mut Progress,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<(ImportResult, Vec<Option<ShotTime>>)> {
    let mut out: ImportResult = vec![None; items.len()];
    let mut dates: Vec<Option<ShotTime>> = vec![None; items.len()];
    // Added up: orphan recovery comes with the ones already discarded.
    progress.total += items.len();
    let now = chrono::Utc::now().timestamp();

    let mut written = std::collections::HashSet::new();
    let mut repaired = std::collections::HashSet::new();
    for (chunk_idx, chunk) in items.chunks(CHUNK).enumerate() {
        if cancel.load(Ordering::Relaxed) {
            progress.cancelled = true;
            break;
        }
        // No purge until the chunk is written to the catalog: an original
        // already present could vanish between the write and the commit.
        let _gate = lib.import_guard();
        // Skip what was already imported from the same source (repeatable
        // import) and what the user permanently deleted. Everything is read
        // from the catalog at once; the files are checked afterwards,
        // without holding the write connection (on a slow or network disk
        // each check can be costly).
        let seen: Vec<Seen> = {
            let db = lib.db();
            chunk
                .iter()
                .map(|it| -> Result<Seen> {
                    let Some((s, id)) = &it.source else {
                        return Ok(Seen::New);
                    };
                    Ok(match db.source_asset(s, id)? {
                        Some(a) => match db.asset_hash(a)? {
                            Some(h) => {
                                let known = known_or_reprocess(&db, &h);
                                Seen::Imported(a, h, known)
                            }
                            None => Seen::New,
                        },
                        None if db.is_tombstoned(s, id)? => Seen::Deleted,
                        None => Seen::New,
                    })
                })
                .collect::<Result<_>>()?
        };
        let state: Vec<Slot> = seen
            .into_iter()
            .map(|s| match s {
                Seen::New => Slot::New,
                Seen::Deleted => Slot::Deleted,
                // Already imported, but its original is no longer on disk
                // (deleted, backup restore): take it again from the source.
                // Same if a verification found it damaged or its size does
                // not match: the source is read again and, if needed, the
                // original is repaired (see `BlobStore::existing`).
                Seen::Imported(a, h, known) => {
                    if blob_looks_intact(lib, &h, known.as_ref()) {
                        Slot::Known(a)
                    } else {
                        Slot::New
                    }
                }
            })
            .collect();

        // On cancel, items not yet started are skipped; those already
        // processed are still written to the catalog below.
        let results: Vec<Option<Result<Processed>>> = chunk
            .par_iter()
            .zip(state.par_iter())
            .map(|(it, st)| {
                (matches!(st, Slot::New) && !cancel.load(Ordering::Relaxed)).then(|| {
                    // A panic on a file (decoder, external library) is an
                    // error of that file, not of the import.
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| process(lib, it)))
                        .unwrap_or_else(|_| Err(anyhow!(tr!(InternalError))))
                })
            })
            .collect();

        // Written originals must be safe on disk before the catalog records
        // them.
        if let Some(h) = results
            .iter()
            .flatten()
            .flatten()
            .find(|p| p.blob.new)
            .map(|p| &p.blob.hash)
        {
            lib.store.durability_barrier(h)?;
        }

        let db = lib.db();
        // The whole chunk in one transaction: if something fails it is
        // rolled back and the shared connection stays usable. The chunk
        // counts are collected separately and go into the progress only if
        // the chunk is committed: after a rollback the end-of-import check
        // must not read back, repair or forget rows that do not exist.
        let tally = db.atomic(|| -> Result<ChunkTally> {
            let mut t = ChunkTally::default();
            for (i, ((it, st), res)) in chunk.iter().zip(state).zip(results).enumerate() {
                let idx = chunk_idx * CHUNK + i;
                if matches!(st, Slot::New) && res.is_none() {
                    // Cancelled before starting.
                    t.cancelled = true;
                    continue;
                }
                t.done += 1;
                t.current = it
                    .path
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let res = match (st, res) {
                    (Slot::Known(id), _) => {
                        // Reimport from Apple Photos: recover the screenshot
                        // marking for items already present too.
                        if it.screenshot {
                            db.set_screenshot(&[id], true)?;
                        }
                        t.ids.push((idx, id));
                        if db.restore_from_trash(id)? {
                            t.restored += 1;
                        } else {
                            t.duplicates += 1;
                        }
                        continue;
                    }
                    (Slot::Deleted, _) => {
                        t.skipped += 1;
                        continue;
                    }
                    (Slot::New, Some(r)) => r,
                    (Slot::New, None) => continue, // ruled out above
                };
                match res {
                    Ok(p) => {
                        t.dates.push((idx, p.meta_time));
                        // A marked blob, or one with another size, read
                        // back intact: the catalog is corrected (mark
                        // removed, true size), as for a freshly written one.
                        db.insert_blob(
                            &p.blob.hash,
                            p.blob.codec,
                            p.blob.orig_size,
                            p.blob.stored_size,
                            p.blob.new || p.blob.reverified,
                        )?;
                        if p.blob.repaired {
                            // A repaired original counts only once, even
                            // if several files have the same content.
                            t.repaired.insert(p.blob.hash.clone());
                        }
                        let (id, new) = db.insert_asset(&p.asset, now)?;
                        if p.blob.new
                            && !written.contains(&p.blob.hash)
                            && t.written_hashes.insert(p.blob.hash.clone())
                        {
                            t.written.push(Written {
                                hash: p.blob.hash.clone(),
                                codec: p.blob.codec,
                                source: it.path.clone(),
                                ext: p.ext,
                                streaming: p.streaming,
                                new_asset: new,
                                orig_size: p.blob.orig_size,
                                stored_size: p.blob.stored_size,
                            });
                        }
                        if new {
                            t.imported += 1;
                            t.bytes_in += p.blob.orig_size;
                            t.bytes_stored += p.blob.stored_size;
                        } else if db.restore_from_trash(id)? {
                            // Same content as an item in the trash.
                            t.restored += 1;
                        } else {
                            t.duplicates += 1;
                        }
                        if let Some((s, sid)) = &it.source {
                            db.map_source(s, sid, id)?;
                        }
                        t.ids.push((idx, id));
                    }
                    Err(e) => t.failures.push(format!("{}: {e:#}", it.path.display())),
                }
            }
            Ok(t)
        })?;
        drop(db);
        // Chunk committed: its counts go into the progress.
        progress.cancelled |= tally.cancelled;
        progress.done += tally.done;
        if !tally.current.is_empty() {
            progress.current = tally.current;
        }
        progress.restored += tally.restored;
        progress.duplicates += tally.duplicates;
        progress.skipped += tally.skipped;
        progress.imported += tally.imported;
        progress.bytes_in += tally.bytes_in;
        progress.bytes_stored += tally.bytes_stored;
        for h in tally.repaired {
            if repaired.insert(h) {
                progress.repaired += 1;
            }
        }
        written.extend(tally.written_hashes);
        progress.written.extend(tally.written);
        for msg in tally.failures {
            progress.fail(msg);
        }
        for (idx, id) in tally.ids {
            out[idx] = Some(id);
        }
        for (idx, d) in tally.dates {
            dates[idx] = Some(d);
        }
        on_progress(progress);
    }
    if cancel.load(Ordering::Relaxed) && progress.done < progress.total {
        progress.cancelled = true;
    }
    if progress.imported > 0 {
        lib.db().optimize();
    }
    Ok((out, dates))
}

/// Cheap check (no content read) that the original of an already imported
/// item is fine: it exists, has the recorded size (`known`, read earlier
/// from the catalog) and the last verification did not mark it damaged.
/// Without holding the catalog: file system only.
fn blob_looks_intact(lib: &Library, hash: &str, known: Option<&crate::store::KnownBlob>) -> bool {
    let Some(k) = known else {
        return false;
    };
    k.damaged.is_none()
        && std::fs::metadata(lib.store.path_for(hash)).is_ok_and(|m| m.len() == k.stored_size)
}

/// What the catalog says about a file to import, before checking the files
/// on disk (see `import_items_dated`).
enum Seen {
    New,
    Deleted,
    /// Already imported from the same source: item, hash and known blob.
    Imported(i64, String, Option<crate::store::KnownBlob>),
}

/// Counts of an import chunk, merged into the progress only if the chunk
/// is committed to the catalog (see `import_items_dated`).
#[derive(Default)]
struct ChunkTally {
    done: usize,
    imported: usize,
    duplicates: usize,
    restored: usize,
    skipped: usize,
    cancelled: bool,
    bytes_in: u64,
    bytes_stored: u64,
    current: String,
    /// Hashes of the repaired originals (one per content).
    repaired: std::collections::HashSet<String>,
    written: Vec<Written>,
    written_hashes: std::collections::HashSet<String>,
    failures: Vec<String>,
    /// (position in the list, item id).
    ids: Vec<(usize, i64)>,
    /// (position in the list, capture date and time zone read from the file).
    dates: Vec<(usize, ShotTime)>,
}

/// Free space margin beyond the originals: thumbnails, catalog, WAL.
const SPACE_MARGIN: u64 = 256 * 1024 * 1024;

/// Space an import needs for `bytes` of new files. An overestimate:
/// duplicates and compression use less.
pub fn space_needed(bytes: u64) -> u64 {
    bytes
        .saturating_add(bytes / 20)
        .saturating_add(SPACE_MARGIN)
}

/// Original of an already imported item: hash and what the catalog knows.
type ImportedBlob = (String, Option<crate::store::KnownBlob>);

/// Items checked per batch during preparation: a catalog reader is not
/// busy for long and cancelling is quick.
const PREFLIGHT_BATCH: usize = 2000;

/// Error if the free space is not enough (`free` unknown: try anyway).
/// The error has the [`ErrorKind::NoSpace`](crate::error::ErrorKind) kind:
/// the UI offers "Import anyway".
pub fn check_space(needed: u64, free: Option<u64>) -> Result<()> {
    match free {
        Some(free) if free < needed => Err(crate::error::coded(
            crate::error::ErrorKind::NoSpace,
            tr!(
                NotEnoughSpace,
                needed = crate::i18n::fmt_bytes(needed),
                free = crate::i18n::fmt_bytes(free)
            ),
        )),
        _ => Ok(()),
    }
}

/// Check before the import: is the space on the library disk enough for
/// the new files (those not yet imported from the same source: a reimport
/// needs no space)? Better to refuse right away than to stop on a full
/// disk. In batches, with progress ("Preparing" phase) and cancellation:
/// false if cancelled. With `skip_space_check` it does nothing.
pub fn preflight(
    lib: &Library,
    items: &[ImportItem],
    opts: ImportOptions,
    cancel: &AtomicBool,
    progress: &Progress,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<bool> {
    if opts.skip_space_check || items.is_empty() {
        return Ok(true);
    }
    let mut report = Progress {
        phase: tr!(PhasePreparing).into(),
        total: items.len(),
        unreadable: progress.unreadable,
        unreadable_dirs: progress.unreadable_dirs.clone(),
        ..Default::default()
    };
    let mut bytes = 0u64;
    for chunk in items.chunks(PREFLIGHT_BATCH) {
        if cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        bytes = bytes_to_write(lib, chunk)?.saturating_add(bytes);
        report.done += chunk.len();
        on_progress(&report);
    }
    check_space(space_needed(bytes), crate::store::free_space(&lib.root))?;
    Ok(true)
}

/// Bytes of the files in `chunk` that the import will actually write: the
/// new ones and those already imported from the same source whose original
/// is missing or marked damaged (see [`preflight`]).
fn bytes_to_write(lib: &Library, chunk: &[ImportItem]) -> Result<u64> {
    // The reader only for catalog lookups, not for the disk.
    // An already imported item counts if its original is missing or marked
    // damaged: the import rewrites it (see `blob_looks_intact`).
    let seen: Vec<(&ImportItem, Option<ImportedBlob>)> = {
        let db = lib.reader();
        let mut v = Vec::with_capacity(chunk.len());
        for it in chunk {
            let known = match &it.source {
                Some((s, id)) => match db.source_asset(s, id)? {
                    Some(a) => match db.asset_hash(a)? {
                        Some(h) => {
                            let k = known_or_reprocess(&db, &h);
                            Some((h, k))
                        }
                        None => None,
                    },
                    None => None,
                },
                None => None,
            };
            v.push((it, known));
        }
        v
    };
    Ok(seen
        .par_iter()
        .filter(|(_, known)| {
            !known
                .as_ref()
                .is_some_and(|(h, k)| blob_looks_intact(lib, h, k.as_ref()))
        })
        .map(|(it, _)| {
            it.size
                .unwrap_or_else(|| std::fs::metadata(&it.path).map(|m| m.len()).unwrap_or(0))
        })
        .fold(|| 0u64, u64::saturating_add)
        .reduce(|| 0u64, u64::saturating_add))
}

/// Maximum length of a Live Photo video paired by name.
const LIVE_MAX_MS: u64 = 6_000;

/// Hints to pair the photo and video of a Live Photo: the identifier the
/// iPhone writes into both, the capture date and the time zone read from
/// the metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveHints {
    pub content_id: Option<String>,
    pub taken_at: Option<i64>,
    /// Time zone written in the file (seconds from UTC), if any.
    pub tz_offset: Option<i32>,
}

impl LiveHints {
    /// `time`: date and time zone already read from the metadata during the
    /// import, if any; otherwise they are read again from the file.
    fn read(path: &Path, kind: Kind, time: Option<ShotTime>) -> Self {
        let (taken_at, tz_offset) = time.unwrap_or_else(|| {
            let m =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| meta::read(path, kind)))
                    .unwrap_or_default();
            (m.taken_at, m.tz_offset)
        });
        let content_id = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            meta::content_identifier(path, kind)
        }))
        .unwrap_or_default();
        Self {
            content_id,
            taken_at,
            tz_offset,
        }
    }
}

/// Are a photo and a video with the same name a Live Photo? If both have
/// the identifier it must match; otherwise, if both have a capture date,
/// they must be at most 2 seconds apart. Videos often store the time in UTC
/// and photos the local one: a time zone difference (multiples of 15
/// minutes, up to 14 hours) does not count, but only if neither has the
/// identifier (an iPhone always writes it into both) and if the time zones
/// written in the files differ or one is missing (with the same time zone
/// the times are comparable as they are).
pub fn live_pair_ok(photo: &LiveHints, video: &LiveHints) -> bool {
    if let (Some(a), Some(b)) = (&photo.content_id, &video.content_id) {
        return a.eq_ignore_ascii_case(b);
    }
    let (Some(a), Some(b)) = (photo.taken_at, video.taken_at) else {
        return true;
    };
    let d = (a - b).unsigned_abs();
    if d <= 2 {
        return true;
    }
    let no_ids = photo.content_id.is_none() && video.content_id.is_none();
    let zones_may_differ = match (photo.tz_offset, video.tz_offset) {
        (Some(x), Some(y)) => x != y,
        _ => true,
    };
    let r = d % 900;
    no_ids && zones_may_differ && d <= 14 * 3600 + 2 && (r <= 2 || r >= 898)
}

/// Identity of a file imported from a folder: path + size + modification
/// date. The path alone is not enough: a memory card formatted and reused
/// brings back the same names (IMG_0001.JPG) with different photos, which
/// would otherwise be mistaken for "already imported".
/// Also returns the size read (for the space check).
fn folder_source_id(p: &Path) -> (String, Option<u64>) {
    let path = p.to_string_lossy();
    match std::fs::metadata(p) {
        Ok(md) => {
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            (format!("{path}|{}|{mtime}", md.len()), Some(md.len()))
        }
        Err(_) => (path.into_owned(), None),
    }
}

/// System folders never to import: Windows and macOS trash and index
/// folders (also on external disks used by another system).
/// Case-insensitive.
const SYSTEM_DIRS: &[&str] = &[
    "$recycle.bin",
    "system volume information",
    ".trashes",
    ".spotlight-v100",
    ".fseventsd",
    ".trash",
];

/// Result of scanning a folder.
#[derive(Debug, Default)]
pub struct Scan {
    /// Supported files, sorted.
    pub files: Vec<PathBuf>,
    /// Unreadable folders or files: (path, error).
    pub unreadable: Vec<(PathBuf, std::io::Error)>,
}

/// Lists the supported files in a folder (recursively), sorted, and the
/// folders that could not be read. If `cancel` becomes true it stops right
/// away and returns `None`.
pub fn scan_folder(root: &Path, cancel: &AtomicBool) -> Option<Scan> {
    let mut scan = Scan::default();
    let walk = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            // The folder chosen by the user is always imported, even if hidden.
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            let lower = name.to_lowercase();
            // Skip hidden files, system folders and library packages (they
            // must be imported with their own importer).
            !name.starts_with('.')
                && !SYSTEM_DIRS.contains(&lower.as_str())
                && !lower.ends_with(".photoslibrary")
                && !lower.ends_with(".photoapp")
        });
    // Check at every entry: on slow or network disks the scan takes minutes.
    for entry in walk.take_while(|_| !cancel.load(Ordering::Relaxed)) {
        match entry {
            Ok(e) => {
                if e.file_type().is_file() && meta::classify(e.path()).is_some() {
                    scan.files.push(e.into_path());
                }
            }
            Err(err) => {
                let path = err
                    .path()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| root.to_path_buf());
                // A link that loops around is not a read error.
                if err.loop_ancestor().is_some() {
                    continue;
                }
                let io = err
                    .into_io_error()
                    .unwrap_or_else(|| std::io::Error::other("walkdir"));
                scan.unreadable.push((path, io));
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    scan.files.sort();
    Some(scan)
}

/// Message for an unreadable folder. On macOS an "operation not permitted"
/// (EPERM) comes from system privacy: Full Disk Access is needed.
pub fn unreadable_message(path: &Path, err: &std::io::Error) -> String {
    if cfg!(target_os = "macos") && err.raw_os_error() == Some(1) {
        tr!(ScanNeedsFullDiskAccess, path = path.display())
    } else {
        tr!(ScanUnreadable, path = path.display(), error = err)
    }
}

/// Imports a folder and links Live Photos (same base name: IMG_1.HEIC + IMG_1.MOV).
/// First a catalog backup, at the end the check of the written originals
/// (see [`ImportGuard`]).
pub fn import_folder(
    lib: &Library,
    root: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<Progress> {
    import_folder_with(lib, root, ImportOptions::default(), cancel, on_progress)
}

/// Like [`import_folder`], with the options (e.g. "Import anyway").
pub fn import_folder_with(
    lib: &Library,
    root: &Path,
    opts: ImportOptions,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<Progress> {
    import_folder_as(
        lib,
        root,
        &root.display().to_string(),
        Progress::default(),
        opts,
        cancel,
        on_progress,
    )
}

/// Like [`import_folder`], with the source name to write to the log and a
/// starting progress (e.g. the unrecognized orphans).
pub(crate) fn import_folder_as(
    lib: &Library,
    root: &Path,
    source: &str,
    seed: Progress,
    opts: ImportOptions,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<Progress> {
    let mut progress = Progress {
        phase: tr!(PhaseScanning).into(),
        ..seed
    };
    on_progress(&progress);
    let finish_cancelled = |mut progress: Progress, on_progress: &mut dyn FnMut(&Progress)| {
        progress.cancelled = true;
        progress.phase = tr!(PhaseDone).into();
        on_progress(&progress);
        Ok(progress)
    };
    let Some(scan) = scan_folder(root, cancel) else {
        return finish_cancelled(progress, on_progress);
    };
    for (path, err) in &scan.unreadable {
        let msg = unreadable_message(path, err);
        progress.unreadable += 1;
        if progress.unreadable_dirs.len() < 200 {
            progress.unreadable_dirs.push(msg.clone());
        }
        // Log only: they are not files that failed to import (the UI shows
        // them separately, with `unreadable_dirs`).
        progress.log_only(msg);
    }
    let files = scan.files;
    // One metadata read per file (identity and size), in parallel: it
    // matters on slow or network disks.
    let items: Vec<ImportItem> = files
        .par_iter()
        .map(|p| {
            let (id, size) = folder_source_id(p);
            ImportItem {
                path: p.clone(),
                source: Some(("folder".into(), id)),
                size,
                ..Default::default()
            }
        })
        .collect();
    if !preflight(lib, &items, opts, cancel, &progress, on_progress)? {
        return finish_cancelled(progress, on_progress);
    }
    let guard = ImportGuard::begin_with(lib, items.len(), opts, &mut progress, on_progress)?;
    progress.phase = tr!(PhaseImporting).into();
    let res = import_items_dated(lib, &items, cancel, &mut progress, on_progress)
        .and_then(|(ids, dates)| link_live_pairs(lib, &files, &ids, &dates));
    // Originals already written are checked again even if the import
    // stopped because of an error.
    if let Err(e) = res {
        guard.finish_failed(lib, &mut progress, on_progress);
        progress.log_only(format!("{e:#}"));
        write_log(lib, &mut progress, source);
        return Err(e);
    }
    guard.finish(lib, &mut progress, on_progress);
    write_log(lib, &mut progress, source);
    progress.phase = tr!(PhaseDone).into();
    on_progress(&progress);
    Ok(progress)
}

/// Live Photo pairing for a folder: photos and short videos with the same
/// base name in the same folder, if identifier or date match (see
/// [`live_pair_ok`]). Pairs already linked are skipped; hints are read in
/// parallel (only the `moov` box of the video); links are written in a
/// single transaction. The capture date is the one read from the metadata
/// during this import; for files not read now (already in the library) it
/// is read again from the file.
fn link_live_pairs(
    lib: &Library,
    files: &[PathBuf],
    ids: &[Option<i64>],
    dates: &[Option<ShotTime>],
) -> Result<()> {
    // (id, path, date and time zone from the metadata if already read)
    type Side = Option<(i64, PathBuf, Option<ShotTime>)>;
    let mut stems: HashMap<(PathBuf, String), (Side, Side)> = HashMap::new();
    for ((p, id), date) in files.iter().zip(ids).zip(dates) {
        let Some(id) = id else { continue };
        let key = (
            p.parent().map(Path::to_path_buf).unwrap_or_default(),
            p.file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default(),
        );
        let e = stems.entry(key).or_default();
        match meta::classify(p) {
            Some(Kind::Video) => e.1 = Some((*id, p.clone(), *date)),
            Some(Kind::Image) => e.0 = Some((*id, p.clone(), *date)),
            _ => {}
        }
    }
    type Candidate<'a> = (
        i64,
        &'a Path,
        Option<ShotTime>,
        i64,
        &'a Path,
        Option<ShotTime>,
    );
    let candidates: Vec<Candidate> = {
        let db = lib.reader();
        let mut v = Vec::new();
        for (photo, video) in stems.values() {
            let (Some((p, pp, pd)), Some((vid, vp, vd))) = (photo, video) else {
                continue;
            };
            // Already linked (reimport): nothing to read again. A photo that
            // already has another Live video keeps it: replacing it would
            // hide the previous video (it is a part, outside the grid).
            if db.live_video_id(*p)?.is_some() {
                continue;
            }
            // Same name is not enough: a long video next to a photo with the
            // same name stays a video of its own. Live Photos last a few
            // seconds.
            if !db.duration_ms(*vid)?.is_some_and(|d| d <= LIVE_MAX_MS) {
                continue;
            }
            v.push((*p, pp.as_path(), *pd, *vid, vp.as_path(), *vd));
        }
        v
    };
    if candidates.is_empty() {
        return Ok(());
    }
    let pairs: Vec<(i64, i64)> = candidates
        .par_iter()
        .filter(|(_, pp, pd, _, vp, vd)| {
            live_pair_ok(
                &LiveHints::read(pp, Kind::Image, *pd),
                &LiveHints::read(vp, Kind::Video, *vd),
            )
        })
        .map(|(p, _, _, v, _, _)| (*p, *v))
        .collect();
    let db = lib.db();
    db.atomic(|| {
        for (p, v) in pairs {
            db.link_live(p, v)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Codec;

    fn hints(id: Option<&str>, t: Option<i64>) -> LiveHints {
        LiveHints {
            content_id: id.map(str::to_string),
            taken_at: t,
            tz_offset: None,
        }
    }

    fn zoned(t: i64, tz: i32) -> LiveHints {
        LiveHints {
            content_id: None,
            taken_at: Some(t),
            tz_offset: Some(tz),
        }
    }

    #[test]
    fn live_pairing_needs_matching_identifier_or_time() {
        let t = 1_700_000_000;
        // Identifiers: they decide.
        assert!(live_pair_ok(
            &hints(Some("ABC"), Some(t)),
            &hints(Some("abc"), Some(t + 5000))
        ));
        assert!(!live_pair_ok(
            &hints(Some("ABC"), Some(t)),
            &hints(Some("XYZ"), Some(t))
        ));
        // Without identifiers: dates within 2 seconds, even with a time zone in between.
        assert!(live_pair_ok(
            &hints(None, Some(t)),
            &hints(None, Some(t + 1))
        ));
        // Only one with the identifier: no time zone tolerance.
        assert!(!live_pair_ok(
            &hints(None, Some(t)),
            &hints(Some("X"), Some(t - 2 * 3600 + 1))
        ));
        assert!(live_pair_ok(
            &hints(None, Some(t)),
            &hints(Some("X"), Some(t + 2))
        ));
        // Time zones written in both: the time zone difference counts only
        // if they differ.
        assert!(live_pair_ok(&zoned(t, 3600), &zoned(t - 3600, 0)));
        assert!(!live_pair_ok(&zoned(t, 3600), &zoned(t - 3600, 3600)));
        assert!(live_pair_ok(&zoned(t, 3600), &hints(None, Some(t - 3600))));
        assert!(live_pair_ok(
            &hints(None, Some(t)),
            &hints(None, Some(t + 5 * 3600 + 1800))
        ));
        assert!(!live_pair_ok(
            &hints(None, Some(t)),
            &hints(None, Some(t + 30))
        ));
        assert!(!live_pair_ok(
            &hints(None, Some(t)),
            &hints(None, Some(t + 20 * 86_400))
        ));
        // An unknown date: the name is enough.
        assert!(live_pair_ok(&hints(None, None), &hints(None, Some(t))));
    }

    /// A test PNG image (not compressed by the store) in `dir`.
    fn png(dir: &Path, name: &str, seed: u8) -> PathBuf {
        let img = image::RgbImage::from_fn(64, 48, |x, y| {
            image::Rgb([x as u8 ^ seed, y as u8, (x + y) as u8 ^ seed])
        });
        let p = dir.join(name);
        img.save(&p).unwrap();
        p
    }

    fn import_one(lib: &Library, item: &ImportItem) -> i64 {
        let ids = import_items(
            lib,
            std::slice::from_ref(item),
            &AtomicBool::new(false),
            &mut Progress::default(),
            &mut |_| {},
        )
        .unwrap();
        ids[0].expect("imported")
    }

    /// The space check also counts already imported items whose original
    /// is missing or marked damaged: the import rewrites them.
    #[test]
    fn preflight_counts_originals_that_will_be_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("L.photoapp")).unwrap();
        let path = png(dir.path(), "a.png", 1);
        let size = std::fs::metadata(&path).unwrap().len();
        let item = ImportItem {
            path,
            source: Some(("prova".into(), "a".into())),
            ..Default::default()
        };
        assert_eq!(
            bytes_to_write(&lib, std::slice::from_ref(&item)).unwrap(),
            size
        );
        let id = import_one(&lib, &item);
        let hash = lib.reader().asset_hash(id).unwrap().unwrap();
        assert_eq!(
            bytes_to_write(&lib, std::slice::from_ref(&item)).unwrap(),
            0
        );
        // Marked damaged by a verification.
        let now = chrono::Utc::now().timestamp();
        lib.db()
            .record_verify(&[(hash.clone(), Damage::Corrupt)], &[], now)
            .unwrap();
        assert_eq!(
            bytes_to_write(&lib, std::slice::from_ref(&item)).unwrap(),
            size
        );
        lib.db()
            .record_verify(&[], std::slice::from_ref(&hash), now)
            .unwrap();
        assert_eq!(
            bytes_to_write(&lib, std::slice::from_ref(&item)).unwrap(),
            0
        );
        // File gone.
        std::fs::remove_file(lib.store.path_for(&hash)).unwrap();
        assert_eq!(
            bytes_to_write(&lib, std::slice::from_ref(&item)).unwrap(),
            size
        );
    }

    /// The end-of-import check uses the catalog codec for the hash and
    /// skips originals the catalog no longer has (deleted in the
    /// meantime): no false "damaged".
    #[test]
    fn end_of_import_check_follows_the_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("L.photoapp")).unwrap();
        let path = png(dir.path(), "a.png", 2);
        let item = ImportItem {
            path: path.clone(),
            ..Default::default()
        };
        let id = import_one(&lib, &item);
        let hash = lib.reader().asset_hash(id).unwrap().unwrap();
        assert_eq!(lib.codec_of(&hash).unwrap(), Codec::Raw);
        let written = |hash: &str, codec| Written {
            hash: hash.to_string(),
            codec,
            source: path.clone(),
            ext: "png".into(),
            streaming: false,
            new_asset: false,
            orig_size: 1,
            stored_size: 1,
        };
        let guard = ImportGuard::begin(&lib, 1).unwrap();
        let mut p = Progress {
            written: vec![
                // Stored by another item with another codec.
                written(&hash, Codec::Zstd),
                // Permanently deleted during the import: no file and no row.
                written(&"e".repeat(64), Codec::Raw),
            ],
            ..Default::default()
        };
        guard.finish(&lib, &mut p, &mut |_| {});
        assert!(p.unverified.is_empty(), "{:?}", p.unverified);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert!(lib
            .reader()
            .blob_known(&hash)
            .unwrap()
            .unwrap()
            .damaged
            .is_none());
    }

    #[test]
    fn space_check_refuses_with_a_clear_message() {
        assert!(check_space(100, None).is_ok());
        assert!(check_space(100, Some(100)).is_ok());
        let e = check_space(3 << 30, Some(1 << 30)).unwrap_err().to_string();
        assert!(e.contains("3.0") && e.contains("1.0"), "{e}");
    }

    #[test]
    fn scan_skips_system_folders_and_reports_unreadable_ones() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for sub in [
            "$RECYCLE.BIN",
            "System Volume Information",
            ".Trashes",
            ".Spotlight-V100",
            ".fseventsd",
            "ok",
        ] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
            std::fs::write(d.join(sub).join("a.jpg"), b"x").unwrap();
        }
        let s = scan_folder(d, &AtomicBool::new(false)).unwrap();
        assert_eq!(s.files, [d.join("ok/a.jpg")]);
        assert!(s.unreadable.is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = d.join("chiusa");
            std::fs::create_dir(&locked).unwrap();
            std::fs::write(locked.join("b.jpg"), b"x").unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let s = scan_folder(d, &AtomicBool::new(false)).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            // As root (some CI) permissions do not matter.
            if std::fs::read_dir(&locked).is_ok() && unsafe { libc::geteuid() } == 0 {
                return;
            }
            assert_eq!(s.unreadable.len(), 1);
            let msg = unreadable_message(&s.unreadable[0].0, &s.unreadable[0].1);
            assert!(msg.contains("chiusa"), "{msg}");
        }
    }
}
