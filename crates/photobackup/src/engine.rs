//! One backup round to a destination.
//!
//! "Mirror" format (unencrypted folder): the destination is an openable
//! library, `<Name>.photoapp/` with
//! - `originals/ab/<hash>`: the stored bytes, identical to the local ones;
//! - `library.db`: catalog, written at the end of every round that gets to
//!   the end (if the round did not copy everything, the marker says so with
//!   `complete: false` and the catalog may name originals not here yet);
//! - `backups/library-<UTC>.db`: one catalog a day (tiered retention);
//! - `edits/`: working copies of external editors;
//! - `photoapp-backup.json`: the marker.
//!
//! Safety rules:
//! - write only into an empty folder or one with the marker of this library
//!   and this installation (taking over must be asked); a backup that was
//!   there and can no longer be found is not redone from scratch without
//!   confirmation (it may be an unplugged disk, with an empty folder in its
//!   place);
//! - every original is verified before or during the copy (a damaged file
//!   replaces nothing) and read back after writing it; it is recorded as
//!   copied only once it is durable on the destination;
//! - an original no longer in the library is deleted from the backup only
//!   after 30 days and if it disappeared before the oldest kept catalog
//!   (see `apply_deletes`), never while the file is still on the local disk,
//!   never in a round with damaged originals, and never too many at once
//!   without confirmation;
//! - once a day, check that the files believed copied are still on the
//!   destination (with the right size).
//!
//! The same round also writes the repository format (S3, encrypted
//! folder): see [`crate::layout`] for names, encryption and manifests.
//!
//! Performance: if the catalog has not changed since the last complete round
//! (see `Library::catalog_mark`) its copy is not redone nor uploaded again;
//! originals are made durable in batches (one barrier every [`BATCH_FILES`]
//! files or [`BATCH_BYTES`] bytes) instead of one by one.

use crate::layout::Layout;
use crate::remote::{Remote, LEGACY_TEMP_PREFIX, TEMP_PREFIX};
use crate::state::{now, Destination, Done, RunEnd, State};
use anyhow::{bail, Context, Result};
use photocore::store::{is_valid_hash, Codec, Damage};
use photocore::Library;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Name of the marker on the destination (the same one a library recognizes
/// and "detaches" if the backup is opened).
pub const MARKER: &str = photocore::library::BACKUP_MARKER;
/// The marker is read from an untrusted destination: beyond this size it is
/// not ours.
const MARKER_MAX: u64 = 64 * 1024;
/// Backup format version.
pub const FORMAT: u32 = 1;
/// How long before an original removed from the library also disappears
/// from the backup, and only when no catalog kept in `backups/` can still
/// name it.
pub const DELETE_AFTER_SECS: i64 = 30 * 86_400;
/// Beyond this share (or [`MASS_DELETE_MAX`]) of originals gone in a single
/// round nothing is marked without confirmation: it may be a wrong catalog,
/// not thousands of intended deletions. Below [`MASS_DELETE_MIN`]
/// confirmation is never needed (small libraries).
pub const MASS_DELETE_FRACTION: f64 = 0.05;
pub const MASS_DELETE_MAX: usize = 500;
pub const MASS_DELETE_MIN: usize = 5;
/// Originals written between one durability barrier and the next.
pub const BATCH_FILES: usize = 256;
pub const BATCH_BYTES: u64 = 256 << 20;
/// How often the files on the destination are checked.
pub const CHECK_EVERY_SECS: i64 = 86_400;
/// At most one catalog in `backups/` every so often (retention keeps one a
/// day anyway).
pub const SNAPSHOT_EVERY_SECS: i64 = 20 * 3600;

/// Bytes read at each step from local sources.
const CHUNK: usize = 1 << 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Marker {
    pub format: u32,
    pub kind: String,
    pub library_id: String,
    pub destination_id: String,
    pub writer: String,
    /// True only after a round that copied everything: during a round, and
    /// after one that left something behind, the backup may have originals
    /// newer than `library.db` or lack some that the catalog names.
    pub complete: bool,
    pub updated_at: i64,
    pub app_version: String,
    /// Grows on every marker write (see [`State::marker_seq`]); 0 in markers
    /// written before it existed.
    #[serde(default)]
    pub seq: u64,
    /// Repository: latest catalog and BLAKE3 hash of its bytes on the
    /// destination (the manifest is authenticated, and so is the catalog
    /// this way).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_hash: Option<String>,
    /// Repository: latest object index and its hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_hash: Option<String>,
    /// Encrypted repository: MAC of the manifest (see `layout`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// The user confirmed taking over from another installation that was
    /// writing to this destination.
    pub take_over: bool,
    /// The user confirmed redoing from scratch a backup that can no longer be
    /// found (see [`BackupError::Missing`]). Does not count as a take-over.
    pub restart: bool,
    /// The user confirmed the held deletions (too many in one round).
    pub confirm_deletes: bool,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Snapshot,
    Originals,
    Edits,
    Finish,
    Cleanup,
}

#[derive(Debug, Clone, Serialize)]
pub struct Progress {
    pub phase: Phase,
    pub done: u64,
    pub total: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub uploaded: u64,
    /// Originals found already identical on the destination (not re-uploaded).
    pub adopted: u64,
    pub bytes: u64,
    /// Damaged or unreadable originals in the library: not copied.
    pub damaged: Vec<String>,
    /// Originals still to copy (round interrupted or skipped).
    pub remaining: u64,
    /// Files not copied because of a local error (read, invalid name): they
    /// are retried on the next round.
    pub failed: u64,
    /// Objects deleted from the backup in this round.
    pub deleted: u64,
    /// Originals gone from the library awaiting confirmation (too many).
    pub held_deletes: u64,
    /// Short round: catalog unchanged, nothing to copy.
    pub quick: bool,
    /// `remaining` was counted (the round reached the originals, or there
    /// was nothing to copy).
    #[serde(skip)]
    pub counted: bool,
}

impl Report {
    /// Everything copied and verified.
    pub fn is_complete(&self) -> bool {
        self.remaining == 0 && self.failed == 0 && self.damaged.is_empty()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// Reached the end: see [`Report::is_complete`].
    Complete(Report),
    Cancelled(Report),
    /// Another installation (or a copy of the library) writes here.
    NeedsTakeOver {
        updated_at: i64,
    },
}

/// Errors the UI explains separately: the code (see [`BackupError::code`])
/// is what ends up in `last_error` and what the UI translates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupError {
    /// Folder not empty and without a marker: not a PhotoApp backup.
    NotEmpty,
    /// Marker of another library.
    OtherLibrary,
    /// Backup format newer than this version.
    TooNew,
    /// Marker unreadable or too large.
    BadMarker,
    /// The backup was there and can no longer be found (different disk,
    /// empty folder in place of the unplugged disk, backup deleted):
    /// confirmation needed.
    Missing,
    /// The backup was opened as a library and is on its own since then.
    Detached,
    /// The destination is unreachable (disk unplugged, network).
    Unreachable,
    /// The library id changed during the round.
    LibraryChanged,
    /// The destination declares a key (or no encryption) different from the
    /// one pinned in the configuration: nothing is written.
    KeyChanged,
    /// Empty encrypted destination (emptied or never set up): it must be
    /// configured again, with the password.
    NeedsSetup,
    /// A destination secret is not in the keychain (deleted, or keychain not
    /// available).
    SecretMissing,
    /// Wrong password for the encrypted backup.
    WrongPassword,
    /// Not enough space in the restore folder.
    NoSpace,
    /// The backup on the destination is not encrypted, but it was expected
    /// to be (encryption requested, or key pinned locally).
    NotEncrypted,
}

impl BackupError {
    pub fn code(self) -> &'static str {
        match self {
            BackupError::NotEmpty => "not_empty",
            BackupError::OtherLibrary => "other_library",
            BackupError::TooNew => "too_new",
            BackupError::BadMarker => "bad_marker",
            BackupError::Missing => "missing",
            BackupError::Detached => "detached",
            BackupError::Unreachable => "unreachable",
            BackupError::LibraryChanged => "library_changed",
            BackupError::KeyChanged => "key_changed",
            BackupError::NeedsSetup => "needs_setup",
            BackupError::SecretMissing => "secret_missing",
            BackupError::WrongPassword => "wrong_password",
            BackupError::NoSpace => "no_space",
            BackupError::NotEncrypted => "not_encrypted",
        }
    }
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for BackupError {}

/// The error says the destination no longer responds (disk unplugged,
/// network down).
pub fn is_unreachable(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<BackupError>(),
        Some(BackupError::Unreachable)
    )
}

/// UI code for a round error: the [`BackupError`] one if present, otherwise
/// the error text.
pub fn error_code(e: &anyhow::Error) -> String {
    match e.downcast_ref::<BackupError>() {
        Some(b) => b.code().to_string(),
        None => format!("{e:#}"),
    }
}

/// Name of the original in the mirror (see [`Layout::blob_name`]).
#[cfg(test)]
fn original_name(hash: &str) -> String {
    format!("originals/{}/{hash}", &hash[..2])
}

/// Hash of the original from its name in the backup.
fn original_hash(name: &str) -> Option<&str> {
    let h = name.strip_prefix("originals/")?.get(3..)?;
    is_valid_hash(h).then_some(h)
}

/// Stamp of an original: if it changes (recompression, repair) it must be
/// copied again even if the hash is the same.
fn original_stamp(codec: &str, stored: u64) -> String {
    format!("{codec}:{stored}")
}

/// Original to copy, from the catalog snapshot taken at the start of the round.
struct Blob {
    hash: String,
    codec: String,
    stored_size: u64,
}

/// Originals in the catalog snapshot, newest first.
fn snapshot_blobs(snapshot: &Path) -> Result<Vec<Blob>> {
    let c = rusqlite::Connection::open_with_flags(
        snapshot,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut st = c.prepare(
        "SELECT b.hash, b.codec, b.stored_size FROM blobs b
         ORDER BY COALESCE((SELECT taken_at FROM assets WHERE hash = b.hash), 0) DESC, b.hash",
    )?;
    let v = st
        .query_map([], |r| {
            Ok(Blob {
                hash: r.get(0)?,
                codec: r.get(1)?,
                stored_size: r.get::<_, i64>(2)?.max(0) as u64,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let all = v.len();
    let v: Vec<Blob> = v.into_iter().filter(|b| is_valid_hash(&b.hash)).collect();
    if v.len() < all {
        log::warn!(
            "backup: {} originals with an invalid hash in the catalog, skipped",
            all - v.len()
        );
    }
    Ok(v)
}

fn library_id_of(snapshot: &Path) -> Result<String> {
    let c = rusqlite::Connection::open_with_flags(
        snapshot,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    Ok(
        c.query_row("SELECT value FROM meta WHERE key='library_id'", [], |r| {
            r.get(0)
        })?,
    )
}

pub(crate) fn read_marker(remote: &dyn Remote) -> Result<Option<Marker>> {
    match remote.stat(MARKER)? {
        None => return Ok(None),
        Some(n) if n > MARKER_MAX => return Err(BackupError::BadMarker.into()),
        Some(_) => {}
    }
    let mut buf = Vec::new();
    remote.get(MARKER, &mut buf)?;
    let m: serde_json::Value = serde_json::from_slice(&buf).map_err(|_| BackupError::BadMarker)?;
    if m.get("format").and_then(|f| f.as_u64()).unwrap_or(0) > FORMAT as u64 {
        return Err(BackupError::TooNew.into());
    }
    let m: Marker = serde_json::from_value(m).map_err(|_| BackupError::BadMarker)?;
    if m.kind != "mirror" {
        return Err(BackupError::BadMarker.into());
    }
    Ok(Some(m))
}

/// A backup opened as a library ("detached" marker, even next to the old
/// not renamed one) is no longer touched.
pub(crate) fn ensure_not_detached(remote: &dyn Remote) -> Result<()> {
    for m in photocore::library::BACKUP_MARKERS_DETACHED {
        if remote.stat(m)?.is_some() {
            return Err(BackupError::Detached.into());
        }
    }
    Ok(())
}

pub(crate) fn write_marker(remote: &dyn Remote, m: &Marker) -> Result<()> {
    let data = serde_json::to_vec_pretty(m)?;
    let (n, sent) = remote.put(MARKER, &mut &data[..])?;
    if !remote.verify(MARKER, n, &sent)? {
        bail!("{}", photocore::tr!(BackupVerifyFailed));
    }
    Ok(())
}

/// Local source of a copy: stops if the round is cancelled (even halfway
/// through a large file) and remembers whether the error is its own, i.e.
/// from the local read and not from the destination.
struct Source<'a, R> {
    inner: R,
    cancel: &'a AtomicBool,
    failed: bool,
    /// Bytes read and their BLAKE3: needed when something else goes to the
    /// destination (encrypted content) and the hash of what is sent no
    /// longer tells whether the right original was read.
    read: u64,
    hasher: Option<blake3::Hasher>,
}

impl<'a, R: Read> Source<'a, R> {
    fn new(inner: R, cancel: &'a AtomicBool) -> Self {
        Self {
            inner,
            cancel,
            failed: false,
            read: 0,
            hasher: None,
        }
    }

    fn hashing(mut self) -> Self {
        self.hasher = Some(blake3::Hasher::new());
        self
    }

    /// Bytes read and their BLAKE3 (only with [`Source::hashing`]).
    fn plain(&self) -> Option<(u64, String)> {
        let h = self.hasher.as_ref()?;
        Some((self.read, h.finalize().to_hex().to_string()))
    }
}

impl<R: Read> Read for Source<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("backup cancelled"));
        }
        let n = self.inner.read(buf).inspect_err(|_| self.failed = true)?;
        self.read += n as u64;
        if let Some(h) = self.hasher.as_mut() {
            h.update(&buf[..n]);
        }
        Ok(n)
    }
}

/// Copies a local file to the destination (durably) and reads it back.
fn put_verified(
    remote: &dyn Remote,
    name: &str,
    src: &Path,
    cancel: &AtomicBool,
) -> Result<(u64, String)> {
    put_verified_as(remote, &Layout::Mirror, name, src, false, cancel)
}

/// Like [`put_verified`], with the bytes in the destination format
/// (encrypted if needed, zstd-compressed if `compress`).
fn put_verified_as(
    remote: &dyn Remote,
    layout: &Layout,
    name: &str,
    src: &Path,
    compress: bool,
    cancel: &AtomicBool,
) -> Result<(u64, String)> {
    let f = std::fs::File::open(src)?;
    let mut s = Source::new(std::io::BufReader::with_capacity(CHUNK, f), cancel);
    let plain: Box<dyn Read + '_> = if compress {
        Box::new(zstd::stream::read::Encoder::new(&mut s, 9)?)
    } else {
        Box::new(&mut s)
    };
    let mut body = layout.wrap(plain)?;
    let (n, sent) = remote.put(name, &mut body)?;
    drop(body);
    verify_written(remote, name, n, &sent)?;
    Ok((n, sent))
}

/// Reads back from the destination what was just written (or has it
/// confirmed, see [`Remote::verify`]).
fn verify_written(remote: &dyn Remote, name: &str, n: u64, sent: &str) -> Result<()> {
    if !remote.verify(name, n, sent)? {
        // A wrong copy must not stay in place of anything.
        let _ = remote.delete(name);
        bail!("{}: {name}", photocore::tr!(BackupVerifyFailed));
    }
    Ok(())
}

/// Name of the catalogs in `backups/` in the backup.
#[cfg(test)]
fn snapshot_name(t: chrono::DateTime<chrono::Utc>) -> String {
    snapshot_name_as(t, ".db")
}

fn snapshot_name_as(t: chrono::DateTime<chrono::Utc>, suffix: &str) -> String {
    format!("library-{}{suffix}", t.format("%Y%m%dT%H%M%SZ"))
}

/// Date of a kept catalog from its name, also when iCloud Drive evicted it
/// from the disk and only the `.library-….db.icloud` placeholder is left,
/// and for duplicates created by sync conflicts (`… 2.db`).
#[cfg(test)]
fn parse_snapshot_name(n: &str) -> Option<i64> {
    parse_snapshot_as(n, ".db")
}

/// Like [`parse_snapshot_name`], for the format's extension (see
/// [`Layout::snapshot_suffix`]).
fn parse_snapshot_as(n: &str, suffix: &str) -> Option<i64> {
    let n = n
        .strip_prefix('.')
        .and_then(|p| p.strip_suffix(".icloud"))
        .unwrap_or(n);
    let s = n.strip_prefix("library-")?.strip_suffix(suffix)?;
    // Duplicate from a sync conflict (`… 2.db`): same day.
    let s = match s.rsplit_once(' ') {
        Some((d, k)) if !k.is_empty() && k.bytes().all(|c| c.is_ascii_digit()) => d,
        _ => s,
    };
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .ok()
        .map(|d| d.and_utc().timestamp())
}

/// Catalogs to delete: keep the latest, one a day for 7 days and one a week
/// for 6 weeks (the latest of each).
#[cfg(test)]
fn snapshots_to_prune(names: &[String], now: i64) -> Vec<String> {
    snapshots_to_prune_as(names, now, ".db")
}

fn snapshots_to_prune_as(names: &[String], now: i64, suffix: &str) -> Vec<String> {
    let mut dated: Vec<(i64, &String)> = names
        .iter()
        .filter_map(|n| parse_snapshot_as(n, suffix).map(|t| (t, n)))
        .collect();
    dated.sort_by_key(|d| std::cmp::Reverse(d.0));
    let mut keep = HashSet::new();
    let mut buckets = HashSet::new();
    for (i, (t, n)) in dated.iter().enumerate() {
        let age = (now - t).max(0);
        let bucket = if age < 7 * 86_400 {
            Some(("day", t.div_euclid(86_400)))
        } else if age < 7 * 7 * 86_400 {
            Some(("week", t.div_euclid(7 * 86_400)))
        } else {
            None
        };
        // The latest is always kept (and takes its day's slot).
        let fresh = bucket.is_some_and(|b| buckets.insert(b));
        if i == 0 || fresh {
            keep.insert(*n);
        }
    }
    dated
        .into_iter()
        .filter(|(_, n)| !keep.contains(n))
        .map(|(_, n)| n.clone())
        .collect()
}

/// Name every file system accepts, including exFAT, NTFS and SMB shares: no
/// `< > " | ? *`, no part ending with a dot or space, no Windows reserved
/// name (CON, PRN, AUX, NUL, COM1-9, LPT1-9, even with an extension).
pub(crate) fn portable_name(name: &str) -> bool {
    name.split('/').all(|p| {
        let base = p
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_ascii_uppercase();
        let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (base.len() == 4
                && (base.starts_with("COM") || base.starts_with("LPT"))
                && base.as_bytes()[3].is_ascii_digit());
        !p.contains(['<', '>', '"', '|', '?', '*']) && !p.ends_with(['.', ' ']) && !reserved
    })
}

/// The error says the destination refuses the name (and not disk full,
/// permissions or other, which stay real errors).
pub(crate) fn is_name_refused(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidFilename
            ) || {
                #[cfg(unix)]
                {
                    matches!(io.raw_os_error(), Some(libc::EINVAL) | Some(libc::EILSEQ))
                }
                #[cfg(not(unix))]
                {
                    false
                }
            }
        })
}

/// Working copies of external editors.
struct Edits {
    /// (name in the backup, path, stamp).
    files: Vec<(String, PathBuf, String)>,
    /// Files that cannot be copied (non-UTF-8 name or with characters the
    /// backup does not accept, like `:`, or refused by the destination: see
    /// [`portable_name`]). They do not make the backup incomplete: such a
    /// name would stay so forever, and the round would never be up to date.
    /// They stay in the registry and protect against deletions.
    skipped: u64,
    /// Folders or files not read: the list may be incomplete, and what is
    /// missing must not be treated as deleted.
    partial: bool,
}

fn edit_files(lib: &Library) -> Edits {
    let root = lib.edits_dir();
    let mut out = Edits {
        files: Vec::new(),
        skipped: 0,
        partial: false,
    };
    let (paths, partial) = walkdir(&root);
    out.partial = partial;
    for e in paths {
        let Ok(rel) = e.strip_prefix(&root) else {
            continue;
        };
        let mut parts = Vec::new();
        let mut utf8 = true;
        for c in rel.components() {
            match c.as_os_str().to_str() {
                Some(p) => parts.push(p),
                None => utf8 = false,
            }
        }
        if parts.iter().any(|p| p.starts_with('.')) {
            continue;
        }
        let name = format!("edits/{}", parts.join("/"));
        // A name the backup cannot represent is not shortened (two files
        // would end up with the same name): skip it and count it.
        if !utf8 || parts.is_empty() || crate::remote::check_rel(&name).is_err() {
            log::warn!(
                "working copy with a name that cannot be copied: {}",
                e.display()
            );
            out.skipped += 1;
            continue;
        }
        let Ok(md) = std::fs::metadata(&e) else {
            out.partial = true;
            continue;
        };
        let mtime = md
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        out.files.push((name, e, format!("{}:{mtime}", md.len())));
    }
    out
}

/// Files under `root` and whether some folder could not be read.
fn walkdir(root: &Path) -> (Vec<PathBuf>, bool) {
    let mut out = Vec::new();
    let mut partial = false;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let rd = match std::fs::read_dir(&d) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && d == root => continue,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        for e in rd {
            let Ok(e) = e else {
                partial = true;
                continue;
            };
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => out.push(e.path()),
                Ok(_) => {}
                Err(_) => partial = true,
            }
        }
    }
    (out, partial)
}

/// Temporary catalog snapshot for the round, removed at the end in any case
/// (with any SQLite side files).
struct TempSnapshot(PathBuf);
impl Drop for TempSnapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for ext in ["-wal", "-shm", "-journal"] {
            let mut p = self.0.clone().into_os_string();
            p.push(ext);
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Removes the temporary catalog snapshots left by an interrupted round
/// (app force-quit, power loss) for this destination.
fn clean_temp_snapshots(tmp_dir: &Path, dest_id: &str) {
    let Ok(rd) = std::fs::read_dir(tmp_dir) else {
        return;
    };
    let prefix = format!("{dest_id}-");
    for e in rd.flatten() {
        if e.file_name().to_string_lossy().starts_with(&prefix) {
            if let Err(err) = std::fs::remove_file(e.path()) {
                log::warn!("backup temporary file not removed: {err}");
            }
        }
    }
}

/// Originals copied but not yet recorded: they become "copied" in the state
/// only after the destination's durability barrier.
#[derive(Default)]
struct Batch {
    items: Vec<Done>,
    bytes: u64,
}

impl Batch {
    fn push(&mut self, d: Done, written: u64) {
        self.items.push(d);
        self.bytes += written;
    }

    fn full(&self) -> bool {
        self.items.len() >= BATCH_FILES || self.bytes >= BATCH_BYTES
    }

    fn flush(&mut self, state: &State, dest: &Destination, remote: &dyn Remote) -> Result<()> {
        if self.items.is_empty() {
            return Ok(());
        }
        remote.barrier()?;
        state.mark_done_many(&dest.id, &self.items)?;
        self.items.clear();
        self.bytes = 0;
        Ok(())
    }
}

/// iCloud Drive placeholder for a file evicted from the disk:
/// `originals/ab/hash` → `originals/ab/.hash.icloud`.
fn icloud_placeholder(name: &str) -> Option<String> {
    let (dir, file) = name.rsplit_once('/')?;
    Some(format!("{dir}/.{file}.icloud"))
}

/// Check of the files on the destination: originals believed copied that
/// are no longer there (or have another size) are forgotten, so the round
/// copies them again. Also removes temporaries left by interrupted writes.
/// Returns how many originals must be copied again.
fn check_destination(
    state: &State,
    dest: &Destination,
    layout: &Layout,
    remote: &dyn Remote,
    cancel: &AtomicBool,
) -> Result<usize> {
    let done = state.objects(&dest.id)?;
    let mut present: HashMap<String, u64> = HashMap::new();
    for i in 0..=255u8 {
        if cancel.load(Ordering::SeqCst) {
            bail!("backup cancelled");
        }
        let dir = format!("{}/{i:02x}", layout.blob_root());
        for (n, size) in remote.list(&dir)? {
            let name = format!("{dir}/{n}");
            if (n.starts_with(TEMP_PREFIX) || n.starts_with(LEGACY_TEMP_PREFIX))
                && n.ends_with(".tmp")
            {
                // A name the destination accepts but we do not (invalid
                // characters) must not stop the check.
                if let Err(e) = remote.delete(&name) {
                    log::warn!("temporary file not deleted ({name}): {e:#}");
                }
                continue;
            }
            present.insert(name, size);
        }
    }
    // iCloud Drive with "Optimize storage" (macOS up to 13) replaces files
    // evicted from the disk with a `.<name>.icloud` placeholder: the file is
    // still in the cloud, it must not be uploaded again.
    if dest.cloud {
        let held: Vec<(String, u64)> = done
            .iter()
            .filter(|(n, _)| !present.contains_key(*n))
            .filter_map(|(n, o)| icloud_placeholder(n).map(|p| (n.clone(), p, o.size)))
            .filter(|(_, p, _)| remote.stat(p).ok().flatten().is_some())
            .map(|(n, _, size)| (n, size))
            .collect();
        present.extend(held);
    }
    // Working copies: few, checked one by one.
    for (n, o) in done.iter().filter(|(n, _)| n.starts_with("edits/")) {
        if cancel.load(Ordering::SeqCst) {
            bail!("backup cancelled");
        }
        if let Some(size) = remote.stat(n)? {
            present.insert(n.clone(), size);
        } else if o.missing_since.is_some() {
            // Already removed from the library and awaiting deletion: not
            // copied again.
            present.insert(n.clone(), o.size);
        }
    }
    // A network volume detached halfway through the listing makes the
    // remaining folders look empty: before forgetting anything, the backup
    // must still be there.
    if layout.read_head(remote)?.is_none() {
        return Err(BackupError::Unreachable.into());
    }
    let blobs = format!("{}/", layout.blob_root());
    let gone: Vec<String> = done
        .iter()
        .filter(|(n, o)| {
            (n.starts_with(&blobs) || n.starts_with("edits/")) && present.get(*n) != Some(&o.size)
        })
        .map(|(n, _)| n.clone())
        .collect();
    if !gone.is_empty() {
        log::warn!(
            "backup {}: {} originals no longer on the destination, copying them again",
            dest.name,
            gone.len()
        );
        state.forget_many(&dest.id, &gone)?;
    }
    Ok(gone.len())
}

/// Runs a backup round to a mirror (see [`run_with`]).
pub fn run(
    lib: &Library,
    state: &State,
    dest: &Destination,
    remote: &dyn Remote,
    opts: Options,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&Progress),
) -> Result<Outcome> {
    run_with(lib, state, dest, &Layout::Mirror, remote, opts, cancel, on)
}

/// Runs a backup round in the `layout` format. The outcome is recorded in
/// the destination state (see [`RunEnd`]) as well as returned.
#[allow(clippy::too_many_arguments)]
pub fn run_with(
    lib: &Library,
    state: &State,
    dest: &Destination,
    layout: &Layout,
    remote: &dyn Remote,
    opts: Options,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&Progress),
) -> Result<Outcome> {
    // The latest destination state (the caller may have an old one): it
    // decides the short round and the missing-backup check.
    let fresh = state.destination(&dest.id)?;
    let dest = fresh.as_ref().unwrap_or(dest);
    let run_id = state.run_started(&dest.id)?;
    let mut rep = Report::default();
    let res = run_inner(lib, state, dest, layout, remote, opts, cancel, on, &mut rep);
    // An error caused by cancellation (even halfway through a file) is a
    // cancellation.
    let res = match res {
        Err(e) if cancel.load(Ordering::SeqCst) => {
            log::info!("backup {}: cancelled ({e:#})", dest.name);
            Ok(Outcome::Cancelled(rep.clone()))
        }
        r => r,
    };
    let msg;
    let end = match &res {
        Ok(Outcome::Complete(r)) if r.is_complete() => RunEnd::Complete,
        Ok(Outcome::Complete(r)) if !r.damaged.is_empty() => RunEnd::Incomplete("damaged"),
        Ok(Outcome::Complete(_)) => RunEnd::Incomplete("incomplete"),
        Ok(Outcome::Cancelled(_)) => RunEnd::Cancelled,
        Ok(Outcome::NeedsTakeOver { .. }) => RunEnd::TakeOver,
        Err(e) => {
            msg = error_code(e);
            RunEnd::Failed(&msg)
        }
    };
    if let Err(e) = state.run_ended(
        run_id,
        &dest.id,
        rep.uploaded,
        rep.bytes,
        rep.deleted,
        rep.counted.then_some(rep.remaining),
        end,
    ) {
        log::warn!("backup state not updated: {e:#}");
    }
    res
}

#[allow(clippy::too_many_arguments)]
fn run_inner(
    lib: &Library,
    state: &State,
    dest: &Destination,
    layout: &Layout,
    remote: &dyn Remote,
    opts: Options,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&Progress),
    rep: &mut Report,
) -> Result<Outcome> {
    let cancelled = || cancel.load(Ordering::SeqCst);
    remote.probe()?;
    let writer = state.writer()?;
    let library_id = lib.reader().library_id()?;
    // Before any copy: a later change makes the next round redo the
    // catalog.
    let mark = lib.catalog_mark();

    // 1. Is the destination ours? A backup opened as a library ("detached"
    // marker, even next to the old not renamed one) is no longer touched.
    layout.ensure_not_detached(remote)?;
    let marker = layout.read_head(remote)?;
    // Ours: same `writer`, same destination, and marker number equal to the
    // last one written from here (or the one before, if the last write
    // failed). Further ahead: a copy of the library, which has the same
    // `writer`, wrote to it. Without numbers (earlier versions) only the
    // rest applies.
    let state_seq = state.marker_seq(&dest.id)?;
    let is_ours = |m: &Marker| {
        m.writer == writer
            && m.destination_id == dest.id
            && (m.seq == 0
                || state_seq == 0
                || m.seq == state_seq
                || m.seq.checked_add(1) == Some(state_seq))
    };
    match &marker {
        None => {
            // Never write into a folder that merely exists.
            if !remote.is_empty()? {
                return Err(BackupError::NotEmpty.into());
            }
            // A backup that was there and is now missing: maybe an unplugged
            // disk, with an empty folder in its place (mount point). Copying
            // everything there again would fill the wrong disk.
            let had_copy = dest.last_ok.is_some() || state.object_count(&dest.id)? > 0;
            if had_copy && !opts.restart {
                return Err(BackupError::Missing.into());
            }
            state.forget_all(&dest.id)?;
        }
        Some(m) if m.library_id != library_id => return Err(BackupError::OtherLibrary.into()),
        Some(m) if !is_ours(m) && !opts.take_over => {
            return Ok(Outcome::NeedsTakeOver {
                updated_at: m.updated_at,
            });
        }
        Some(m) if !is_ours(m) => {
            // Take-over confirmed: the local state does not apply to this backup.
            log::info!(
                "backup: taking over from {} ({})",
                m.writer,
                m.destination_id
            );
            state.forget_all(&dest.id)?;
        }
        Some(_) => {}
    }
    let ours = marker.as_ref().is_some_and(is_ours);
    let ours_and_complete = ours && marker.as_ref().is_some_and(|m| m.complete);

    let tmp_dir = lib.root.join("backup").join("tmp");
    clean_temp_snapshots(&tmp_dir, &dest.id);

    // 2. Once a day: are the files believed copied still there? Also for an
    // incomplete backup (a damaged original leaves it so forever): files
    // lost elsewhere must not go unnoticed.
    let mut drifted = 0;
    if ours
        && dest
            .checked_at
            .is_none_or(|t| now() - t >= CHECK_EVERY_SECS)
    {
        drifted = check_destination(state, dest, layout, remote, cancel)?;
        state.set_checked(&dest.id, now())?;
    }

    // 3. Short round: catalog equal to the one already copied, backup complete.
    let quick = drifted == 0
        && ours_and_complete
        && !opts.take_over
        && !opts.restart
        && !opts.confirm_deletes
        && dest.pending_deletes == 0
        && dest.remaining == Some(0)
        && dest.catalog_mark.as_deref() == Some(mark.as_str())
        // Without a catalog the backup does not open: if missing, redo it.
        && layout.catalog_present(remote, marker.as_ref())?;
    rep.quick = quick;

    // In the repository the last round's catalog and index stay valid until
    // a round writes new ones.
    let prev = |f: fn(&Marker) -> &Option<String>| marker.as_ref().and_then(|m| f(m).clone());
    let mut marker = Marker {
        format: FORMAT,
        kind: layout.kind().into(),
        library_id: library_id.clone(),
        destination_id: dest.id.clone(),
        writer,
        complete: false,
        updated_at: now(),
        app_version: env!("CARGO_PKG_VERSION").into(),
        seq: marker.as_ref().map_or(0, |m| m.seq),
        catalog: prev(|m| &m.catalog),
        catalog_hash: prev(|m| &m.catalog_hash),
        index: prev(|m| &m.index),
        index_hash: prev(|m| &m.index_hash),
        mac: None,
    };
    // The number is recorded before writing the marker: if the write fails,
    // the marker stays one behind (see `is_ours`).
    let write_marker = |m: &mut Marker| -> Result<()> {
        // The backup may have been opened as a library during the round:
        // from then on it is no longer touched.
        layout.ensure_not_detached(remote)?;
        m.seq = m.seq.checked_add(1).context("marker number")?;
        state.set_marker_seq(&dest.id, m.seq)?;
        layout.write_head(remote, m)
    };
    let mut damaged: Vec<(String, Damage)> = Vec::new();
    let mut snap: Option<TempSnapshot> = None;
    let mut blobs: Vec<Blob> = Vec::new();
    let done: HashMap<String, crate::state::Object>;
    let mut wrote_snapshot = false;

    if quick {
        rep.counted = true;
        done = state.objects_light(&dest.id)?;
    } else {
        write_marker(&mut marker)?;

        // 4. Consistent catalog snapshot, with integrity check.
        on(&Progress {
            phase: Phase::Snapshot,
            done: 0,
            total: 0,
            bytes: 0,
        });
        std::fs::create_dir_all(&tmp_dir)?;
        let started = chrono::Utc::now();
        let s =
            TempSnapshot(tmp_dir.join(format!("{}-{}.db", dest.id, started.timestamp_millis())));
        lib.snapshot_catalog(&s.0)?;
        if library_id_of(&s.0)? != library_id {
            return Err(BackupError::LibraryChanged.into());
        }

        // The originals named by this catalog are not gone: the mark is
        // cleared before the catalog reaches `backups/`, so no kept catalog
        // names an original still marked from before (even if the round is
        // then interrupted).
        blobs = snapshot_blobs(&s.0)?;
        done = state.objects(&dest.id)?;
        let back: Vec<String> = blobs
            .iter()
            .map(|b| layout.blob_name(&b.hash))
            .filter(|n| done.get(n).is_some_and(|o| o.missing_since.is_some()))
            .collect();
        state.set_missing(&dest.id, &back, None)?;

        // 5. One catalog a day in `backups/`, straight to the destination.
        // In the repository every round's catalog (compressed, encrypted if
        // needed) goes into `catalog/`: it is the only one, there is no
        // `library.db`.
        let dir = layout.snapshot_dir();
        let suffix = layout.snapshot_suffix();
        let newest = if layout.is_mirror() {
            remote
                .list(dir)?
                .iter()
                .filter_map(|(n, _)| parse_snapshot_as(n, suffix))
                // A name with a future date (wrong clock, file put there by
                // hand) must not stop the daily catalogs forever.
                .filter(|&t| t <= started.timestamp())
                .max()
        } else {
            None
        };
        if newest.is_none_or(|t| started.timestamp() - t >= SNAPSHOT_EVERY_SECS) {
            let name = format!("{dir}/{}", snapshot_name_as(started, suffix));
            let (_, sent) =
                put_verified_as(remote, layout, &name, &s.0, !layout.is_mirror(), cancel)?;
            if !layout.is_mirror() {
                marker.catalog = Some(name);
                marker.catalog_hash = Some(sent);
            }
            wrote_snapshot = true;
        }

        // 6. Originals to copy.
        snap = Some(s);
        let todo: Vec<&Blob> = blobs
            .iter()
            .filter(|b| {
                done.get(&layout.blob_name(&b.hash))
                    .and_then(|o| o.stamp.as_deref())
                    != Some(original_stamp(&b.codec, b.stored_size).as_str())
            })
            .collect();
        let total = todo.len() as u64;
        rep.remaining = total;
        rep.counted = true;
        let mut batch = Batch::default();
        for (i, b) in todo.iter().enumerate() {
            if cancelled() {
                batch.flush(state, dest, remote)?;
                return Ok(Outcome::Cancelled(rep.clone()));
            }
            on(&Progress {
                phase: Phase::Originals,
                done: i as u64,
                total,
                bytes: rep.bytes,
            });
            let copied = match copy_original(lib, layout, remote, b, dest.cloud, cancel) {
                Ok(c) => c,
                Err(e) => {
                    // Destination error: what is already written is recorded
                    // if the barrier succeeds, the rest is adopted on the
                    // next round.
                    if let Err(f) = batch.flush(state, dest, remote) {
                        log::warn!("barrier after an error failed: {f:#}");
                    }
                    return Err(e);
                }
            };
            let entry = |n: u64, hash: String| Done {
                name: layout.blob_name(&b.hash),
                size: n,
                hash,
                stamp: Some(original_stamp(&b.codec, b.stored_size)),
                plain: Some(b.hash.clone()),
            };
            match copied {
                Copied::Adopted(n, hash) => {
                    batch.push(entry(n, hash), 0);
                    rep.adopted += 1;
                    rep.remaining -= 1;
                }
                Copied::Done(n, hash) => {
                    batch.push(entry(n, hash), n);
                    rep.uploaded += 1;
                    rep.bytes += n;
                    rep.remaining -= 1;
                }
                Copied::Skipped => {}
                Copied::Damaged(d) => {
                    rep.damaged.push(b.hash.clone());
                    damaged.push((b.hash.clone(), d));
                }
                Copied::Failed(msg) => {
                    log::warn!("original not copied {}: {msg}", b.hash);
                    rep.failed += 1;
                }
            }
            if batch.full() {
                batch.flush(state, dest, remote)?;
            }
        }
        batch.flush(state, dest, remote)?;
        if !damaged.is_empty() {
            // Like the library verification: the UI shows them.
            if let Err(e) = lib.db().record_verify(&damaged, &[], now()) {
                log::warn!("damaged originals not recorded: {e:#}");
            }
        }
    }

    // 7. Working copies of external editors.
    let mut edits = edit_files(lib);
    // Not all working copies readable: the backup is not complete.
    if edits.partial {
        rep.failed += 1;
    }
    // (path in the library `edits/…`, name on the destination, file, stamp)
    let edit_names: Vec<(&String, String, &PathBuf, &String)> = edits
        .files
        .iter()
        .map(|(rel, path, stamp)| (rel, layout.edit_name(rel), path, stamp))
        .collect();
    let todo_edits: Vec<_> = edit_names
        .iter()
        .filter(|(_, n, _, stamp)| {
            done.get(n).and_then(|o| o.stamp.as_deref()) != Some(stamp.as_str())
        })
        .collect();
    let mut refused_names = 0;
    let mut edits_written = 0u64;
    // Short round in the repository: working copies marked as done must
    // also reach the index. If the round stops earlier, the cleared catalog
    // mark makes the next round complete (and write index and manifest);
    // it is set again after the manifest.
    let had_edits = !todo_edits.is_empty();
    if quick && !layout.is_mirror() && had_edits {
        state.set_catalog_mark(&dest.id, None)?;
    }
    for (i, (rel, name, path, stamp)) in todo_edits.iter().enumerate() {
        if cancelled() {
            return Ok(Outcome::Cancelled(rep.clone()));
        }
        on(&Progress {
            phase: Phase::Edits,
            done: i as u64,
            total: todo_edits.len() as u64,
            bytes: rep.bytes,
        });
        match put_verified_as(remote, layout, name, path, false, cancel) {
            Ok((n, h)) => {
                state.mark_done(&dest.id, name, n, &h, Some(stamp), Some(rel))?;
                rep.bytes += n;
                edits_written += 1;
            }
            Err(e) if cancelled() => return Err(e),
            // A working copy may disappear while being copied (the editor
            // rewrites it): retry on the next round without counting it.
            Err(e) if !path.exists() => log::info!("working copy disappeared: {e:#}"),
            // Destination gone: the round stops.
            Err(e) if remote.probe().is_err() => return Err(e),
            // Name this destination does not accept (exFAT, NTFS, SMB:
            // `? * " < > |`, trailing dot or space, CON, NUL…): it would stay
            // so forever, like names that cannot be copied (see `Edits`).
            Err(e) if !portable_name(rel) && is_name_refused(&e) => {
                log::warn!("working copy with a name refused by the destination {name}: {e:#}");
                refused_names += 1;
            }
            // Error on this file only (locked by an editor): the others go
            // on.
            Err(e) => {
                log::warn!("working copy not copied {name}: {e:#}");
                rep.failed += 1;
            }
        }
    }
    edits.skipped += refused_names;
    let live_edits: Vec<String> = edit_names.into_iter().map(|(_, n, _, _)| n).collect();

    // 8. Closing: catalog and marker last (only if the catalog was
    // snapshotted in this round).
    let closed = snap.is_some();
    let deleted_before = rep.deleted;
    if let Some(s) = &snap {
        on(&Progress {
            phase: Phase::Finish,
            done: 0,
            total: 0,
            bytes: rep.bytes,
        });
        layout.ensure_not_detached(remote)?;
        if layout.is_mirror() {
            put_verified(remote, "library.db", &s.0, cancel)?;
        } else {
            let (name, sent) = write_index(state, dest, layout, remote, cancel)?;
            marker.index = Some(name);
            marker.index_hash = Some(sent);
        }
        marker.complete = rep.is_complete();
        marker.updated_at = now();
        write_marker(&mut marker)?;
        // Only a complete backup allows the short round next time.
        state.set_catalog_mark(&dest.id, marker.complete.then_some(mark.as_str()))?;
    }
    drop(snap);

    // 9. Deletions (never with damaged originals in this round).
    on(&Progress {
        phase: Phase::Cleanup,
        done: 0,
        total: 0,
        bytes: rep.bytes,
    });
    if damaged.is_empty() {
        let mut live: HashSet<String> = blobs.iter().map(|b| layout.blob_name(&b.hash)).collect();
        drop(blobs);
        live.extend(live_edits);
        if edits.partial || edits.skipped > 0 {
            // Incomplete list of working copies: none is considered deleted
            // in this round.
            live.extend(done.keys().filter(|n| n.starts_with("edits/")).cloned());
        }
        let known = if quick {
            state.object_count(&dest.id)? as usize
        } else {
            done.len()
        };
        if let Err(e) = apply_deletes(
            lib, state, dest, layout, remote, &done, &live, known, quick, opts, rep,
        ) {
            // The short round only looks at originals already marked:
            // without this, those gone in this round would never be marked
            // until the catalog changes.
            if let Err(e2) = state.set_catalog_mark(&dest.id, None) {
                log::warn!("catalog mark not cleared: {e2:#}");
            }
            return Err(e);
        }
    }

    // In the repository the index tells restore where the working copies
    // are, which are always rewritten under the same name: a short round
    // that copied some, or deleted something, writes a new index and
    // manifest (otherwise the index would have old hashes).
    if !closed && !layout.is_mirror() && (edits_written > 0 || rep.deleted > deleted_before) {
        let res = (|| -> Result<()> {
            let (name, sent) = write_index(state, dest, layout, remote, cancel)?;
            marker.index = Some(name);
            marker.index_hash = Some(sent);
            marker.complete = rep.is_complete();
            marker.updated_at = now();
            write_marker(&mut marker)
        })();
        if let Err(e) = res {
            // The next round is complete and rewrites the index.
            if let Err(e2) = state.set_catalog_mark(&dest.id, None) {
                log::warn!("catalog mark not cleared: {e2:#}");
            }
            return Err(e);
        }
    }
    if quick && !layout.is_mirror() && had_edits && marker.complete {
        state.set_catalog_mark(&dest.id, Some(mark.as_str()))?;
    }

    // 10. Retention of the catalogs in the backup.
    if wrote_snapshot {
        let dir = layout.snapshot_dir();
        let names: Vec<String> = remote.list(dir)?.into_iter().map(|(n, _)| n).collect();
        // Never the catalog the just-written manifest points to (a catalog
        // with a later date on the same day, because of a moved clock or
        // another computer, would get it picked).
        let current = marker
            .catalog
            .as_deref()
            .and_then(|c| c.strip_prefix(&format!("{dir}/")));
        for n in snapshots_to_prune_as(&names, now(), layout.snapshot_suffix())
            .into_iter()
            .filter(|n| Some(n.as_str()) != current)
        {
            // The backup is already complete: a leftover old catalog does not
            // make it fail, retry at the next catalog.
            if let Err(e) = remote.delete(&format!("{dir}/{n}")) {
                log::warn!("old catalog not deleted ({n}): {e:#}");
            }
        }
    }
    if !layout.is_mirror() {
        prune_indexes(layout, remote, marker.index.as_deref());
    }
    Ok(Outcome::Complete(rep.clone()))
}

/// Object in a repository's index.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexEntry {
    /// Name on the destination.
    pub name: String,
    /// Hash of the original or path of the working copy (`edits/…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain: Option<String>,
    /// Bytes on the destination and their BLAKE3.
    pub size: u64,
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_since: Option<i64>,
}

/// Index of a repository: what is on the destination, for restoring the
/// working copies (whose names do not reveal the path).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Index {
    pub format: u32,
    pub objects: Vec<IndexEntry>,
}

/// Writes the index of the copied objects: compressed, encrypted if needed,
/// under a new name (nothing is overwritten). Returns name and hash.
fn write_index(
    state: &State,
    dest: &Destination,
    layout: &Layout,
    remote: &dyn Remote,
    cancel: &AtomicBool,
) -> Result<(String, String)> {
    let mut objects: Vec<IndexEntry> = state
        .objects(&dest.id)?
        .into_iter()
        .map(|(name, o)| IndexEntry {
            name,
            plain: o.plain,
            size: o.size,
            hash: o.hash,
            missing_since: o.missing_since,
        })
        .collect();
    objects.sort_by(|a, b| a.name.cmp(&b.name));
    let json = serde_json::to_vec(&Index {
        format: FORMAT,
        objects,
    })?;
    let name = format!(
        "index/{:015}{}",
        chrono::Utc::now().timestamp_millis(),
        layout.index_suffix()
    );
    let mut src = Source::new(&json[..], cancel);
    let z = zstd::stream::read::Encoder::new(&mut src, 9)?;
    let mut body = layout.wrap(Box::new(z))?;
    let (n, sent) = remote.put(&name, &mut body)?;
    drop(body);
    verify_written(remote, &name, n, &sent)?;
    Ok((name, sent))
}

/// Removes old indexes (keeping the latest ones and the manifest's).
/// An index that cannot be deleted stays, harmlessly.
fn prune_indexes(layout: &Layout, remote: &dyn Remote, current: Option<&str>) {
    let suffix = layout.index_suffix();
    let mut names: Vec<String> = match remote.list("index") {
        Ok(v) => v
            .into_iter()
            .map(|(n, _)| n)
            .filter(|n| n.ends_with(suffix))
            .collect(),
        Err(e) => {
            log::info!("backup indexes not listed: {e:#}");
            return;
        }
    };
    names.sort_unstable_by(|a, b| b.cmp(a));
    for n in names.into_iter().skip(crate::layout::INDEXES_KEPT) {
        let path = format!("index/{n}");
        if Some(path.as_str()) == current {
            continue;
        }
        if let Err(e) = remote.delete(&path) {
            log::info!("old index not deleted ({n}): {e:#}");
        }
    }
}

enum Copied {
    Done(u64, String),
    /// Was already on the destination, identical.
    Adopted(u64, String),
    /// No longer in the library, or changed after the catalog snapshot:
    /// picked up again on the next round.
    Skipped,
    Damaged(Damage),
    /// Local error on this original only: retried on the next round.
    Failed(String),
}

/// Is the original still in the catalog with the same codec and size?
fn still_live(lib: &Library, b: &Blob, codec: Codec) -> Result<bool> {
    Ok(lib.reader().blob_live(&b.hash)? == Some((codec, b.stored_size)))
}

/// Copies an original. Destination errors are returned as errors (the round
/// stops); errors of this file only as `Failed`.
fn copy_original(
    lib: &Library,
    layout: &Layout,
    remote: &dyn Remote,
    b: &Blob,
    cloud: bool,
    cancel: &AtomicBool,
) -> Result<Copied> {
    let fail = |e: &dyn std::fmt::Display| Ok(Copied::Failed(e.to_string()));
    let codec = match Codec::parse(&b.codec) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let path = lib.store.path_for(&b.hash);
    // Checks and opening under the store lock: no permanent deletion in
    // between. Then the lock is released: copying a video to a slow NAS may
    // take minutes, and emptying the trash or importing must not wait for
    // it. The open file stays readable even if it is deleted meanwhile
    // (Unix; on Windows the standard library opens it allowing deletion,
    // which happens on close).
    let mut file = {
        let _gate = lib.store_read_guard();
        match still_live(lib, b, codec) {
            Ok(true) => {}
            // Deleted or changed after the catalog snapshot.
            Ok(false) => return Ok(Copied::Skipped),
            Err(e) => return fail(&format!("{e:#}")),
        }
        match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Copied::Damaged(Damage::Unreadable))
            }
            Err(e) => return fail(&e),
        }
    };
    match file.metadata() {
        // The catalog says another size: original truncated or damaged.
        Ok(m) if m.len() != b.stored_size => return Ok(Copied::Damaged(Damage::Corrupt)),
        Ok(_) => {}
        Err(e) => return fail(&e),
    }
    // A damaged original is not copied. For uncompressed files the hash of
    // the bytes is the original's hash: it is checked during the copy (one
    // read less). The others are decoded first.
    if codec != Codec::Raw {
        match lib.store.verify(&b.hash, codec) {
            Ok(true) => {}
            _ if !still_live(lib, b, codec).unwrap_or(true) => return Ok(Copied::Skipped),
            Ok(false) => return Ok(Copied::Damaged(Damage::Corrupt)),
            Err(e) => {
                log::warn!("unreadable original {}: {e:#}", b.hash);
                return Ok(Copied::Damaged(Damage::Unreadable));
            }
        }
    }
    let name = layout.blob_name(&b.hash);
    // Already on the destination (copy adopted after a take-over or after
    // losing the local state): kept if identical, without uploading it again.
    let existing = remote.stat(&name)?;
    if layout.encrypted() {
        // Encrypted: the content cannot be compared without the password.
        // The name comes from the local key (it is exactly this original)
        // and the size of an age file depends almost only on the plaintext
        // one; the bytes are checked by the full verification and on
        // restore, where age and BLAKE3 detect any tampering.
        if let Some(e) = existing.filter(|&e| layout.plausible_sent_len(b.stored_size, e)) {
            let (n, h) = remote.read_back(&name)?;
            if n == e {
                return Ok(Copied::Adopted(n, h));
            }
        }
    } else if existing == Some(b.stored_size) {
        let local = if codec == Codec::Raw {
            b.hash.clone()
        } else {
            let mut s = Source::new(std::io::BufReader::with_capacity(CHUNK, &file), cancel);
            match crate::remote::pump(&mut s, &mut std::io::sink()) {
                Ok((_, h)) => h,
                Err(_) if cancel.load(Ordering::SeqCst) => bail!("backup cancelled"),
                Err(e) => return fail(&format!("{e:#}")),
            }
        };
        // In a cloud-synced folder reading back would download the file
        // again (the whole library, after a take-over): the size is enough.
        // Accepted risk: names are content hashes and only PhotoApp writes
        // them, verifying them right after writing.
        if cloud || remote.read_back(&name)? == (b.stored_size, local.clone()) {
            return Ok(Copied::Adopted(b.stored_size, local));
        }
    }
    if let Err(e) = file.rewind() {
        return fail(&e);
    }
    // A file with this name is already there but does not match. For
    // uncompressed files the original is checked during the copy, i.e. after
    // replacing what was there: here instead before, so that a damaged
    // original does not overwrite a possibly good copy.
    if codec == Codec::Raw && existing.is_some() {
        let mut s = Source::new(std::io::BufReader::with_capacity(CHUNK, &file), cancel);
        match crate::remote::pump(&mut s, &mut std::io::sink()) {
            Ok((_, h)) if h == b.hash => {}
            Ok(_) => return Ok(Copied::Damaged(Damage::Corrupt)),
            Err(_) if cancel.load(Ordering::SeqCst) => bail!("backup cancelled"),
            Err(_) if s.failed => return Ok(Copied::Damaged(Damage::Unreadable)),
            Err(e) => return fail(&format!("{e:#}")),
        }
        if let Err(e) = file.rewind() {
            return fail(&e);
        }
    }
    let mut src = Source::new(std::io::BufReader::with_capacity(CHUNK, file), cancel);
    if layout.encrypted() {
        src = src.hashing();
    }
    let res = layout
        .wrap(Box::new(&mut src))
        .and_then(|mut body| remote.put_batched(&name, &mut body));
    let (n, sent) = match res {
        Ok(r) => r,
        Err(_) if src.failed => return Ok(Copied::Damaged(Damage::Unreadable)),
        Err(e) => return Err(e),
    };
    verify_written(remote, &name, n, &sent)?;
    // What was read from the original: the bytes sent, or the plaintext
    // ones if the encrypted content goes to the destination.
    let (plain_n, plain_h) = src.plain().unwrap_or((n, sent.clone()));
    if plain_n != b.stored_size || (codec == Codec::Raw && plain_h != b.hash) {
        // Read something different from the recorded original: the copy is
        // invalid and is removed.
        remote.delete(&name)?;
        return Ok(Copied::Damaged(Damage::Corrupt));
    }
    Ok(Copied::Done(n, sent))
}

/// Original still on the local disk (even if the catalog no longer names
/// it, e.g. after restoring an older catalog): its copy is not deleted. In
/// the repository the name does not tell which original it is: the state
/// does (`plain`), and without it the copy is kept to be safe.
fn still_on_disk(lib: &Library, layout: &Layout, name: &str, o: &crate::state::Object) -> bool {
    let hash = match o.plain.as_deref() {
        Some(p) if is_valid_hash(p) => p,
        // Working copy.
        Some(_) => return false,
        None if layout.is_mirror() => match original_hash(name) {
            Some(h) => h,
            None => return false,
        },
        None => return name.starts_with(layout.blob_root()),
    };
    lib.store.path_for(hash).exists()
}

#[allow(clippy::too_many_arguments)]
fn apply_deletes(
    lib: &Library,
    state: &State,
    dest: &Destination,
    layout: &Layout,
    remote: &dyn Remote,
    done: &HashMap<String, crate::state::Object>,
    live: &HashSet<String>,
    known: usize,
    quick: bool,
    opts: Options,
    rep: &mut Report,
) -> Result<()> {
    let t = now();
    let is_live =
        |n: &str| live.contains(n) || done.get(n).is_none_or(|o| still_on_disk(lib, layout, n, o));
    let back: Vec<String> = done
        .iter()
        .filter(|(n, o)| o.missing_since.is_some() && is_live(n))
        .map(|(n, _)| n.clone())
        .collect();
    state.set_missing(&dest.id, &back, None)?;
    // In the short round unmarked originals are not in the list (the
    // catalog did not change): only working copies are looked at.
    let blobs = format!("{}/", layout.blob_root());
    let newly: Vec<String> = done
        .iter()
        .filter(|(n, o)| o.missing_since.is_none() && !(quick && n.starts_with(&blobs)))
        .filter(|(n, _)| !is_live(n))
        .map(|(n, _)| n.clone())
        .collect();
    let expired = |s: i64| t - s >= DELETE_AFTER_SECS;
    let has_expired = done
        .iter()
        .any(|(n, o)| o.missing_since.is_some_and(expired) && !is_live(n));
    // Catalogs kept in `backups/` may name files that disappeared after
    // them: restoring that catalog would look for them. They are listed only
    // when needed (files to mark or delete); a listing that cannot be read
    // stops the round, as in step 5.
    let snapshots: Vec<i64> = if newly.is_empty() && !has_expired {
        Vec::new()
    } else {
        remote
            .list(layout.snapshot_dir())?
            .iter()
            .filter_map(|(n, _)| parse_snapshot_as(n, layout.snapshot_suffix()))
            .collect()
    };
    let limit =
        ((known as f64 * MASS_DELETE_FRACTION) as usize).clamp(MASS_DELETE_MIN, MASS_DELETE_MAX);
    if newly.len() > limit && !opts.confirm_deletes {
        rep.held_deletes = newly.len() as u64;
        state.set_pending_deletes(&dest.id, newly.len() as u64)?;
    } else {
        // The mark is never before an existing catalog, even with a moved
        // clock or catalogs written by another computer: every catalog that
        // may name the file has a date not later than the mark.
        let mark = snapshots.iter().copied().fold(t, i64::max);
        state.set_missing(&dest.id, &newly, Some(mark))?;
        state.set_pending_deletes(&dest.id, 0)?;
    }
    if !has_expired {
        return Ok(());
    }
    // Delete only what disappeared before the oldest kept catalog, which
    // therefore does not name it. Safe also with respect to this round's own
    // catalog, which has the round's start date: the wait is at least 30
    // days and ends only when a newer catalog has been written and the
    // earlier ones have left retention (usually 5-7 weeks; with an idle
    // library the copies stay). Step 5 always leaves at least one catalog:
    // if there is no valid one the destination was touched from outside,
    // and nothing is deleted.
    let Some(oldest_snapshot) = snapshots.iter().copied().min() else {
        log::warn!("no valid catalog in backups/: deletions postponed");
        return Ok(());
    };
    for (n, o) in done {
        if is_live(n) {
            continue;
        }
        if o.missing_since
            .is_some_and(|s| expired(s) && oldest_snapshot > s)
        {
            // A file that cannot be removed (read-only, held open by an
            // antivirus) neither stops the round nor makes it fail: all the
            // copies are there. It stays recorded and is retried next round.
            match remote.delete(n) {
                Ok(()) => {
                    state.forget(&dest.id, n)?;
                    rep.deleted += 1;
                }
                // Destination gone: the round stops.
                Err(e) if remote.probe().is_err() => return Err(e),
                Err(e) => log::warn!("expired copy not deleted ({n}): {e:#}"),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::fake::FakeRemote;
    use crate::remote::FsRemote;
    use photocore::import;
    use std::sync::atomic::AtomicBool;

    fn photo(dir: &Path, name: &str, seed: u8) {
        let img = image::RgbImage::from_fn(16, 12, |x, y| {
            image::Rgb([seed, (x * 10) as u8, (y * 20) as u8])
        });
        img.save(dir.join(name)).unwrap();
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        src: PathBuf,
        lib: Library,
        state: State,
        dest: Destination,
    }

    fn fixture(n: u8) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        for i in 0..n {
            photo(&src, &format!("p{i}.png"), i * 7 + 1);
        }
        let lib = Library::open(dir.path().join("L.photoapp")).unwrap();
        import::import_folder(&lib, &src, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let state = State::open(&lib.root).unwrap();
        let dest = state
            .add_destination("folder", "Test", &serde_json::json!({}), false)
            .unwrap();
        Fixture {
            _dir: dir,
            src,
            lib,
            state,
            dest,
        }
    }

    fn go(f: &Fixture, r: &dyn Remote, opts: Options) -> Result<Outcome> {
        run(
            &f.lib,
            &f.state,
            &f.dest,
            r,
            opts,
            &AtomicBool::new(false),
            &mut |_| {},
        )
    }

    fn complete(o: Outcome) -> Report {
        match o {
            Outcome::Complete(r) => r,
            o => panic!("round not complete: {o:?}"),
        }
    }

    #[test]
    fn mirror_is_an_openable_library_that_verifies() {
        let f = fixture(3);
        let out = f._dir.path().join("Disk");
        std::fs::create_dir_all(&out).unwrap();
        let r = FsRemote::new(out.join("L.photoapp"));
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.uploaded, 3);
        // A second round copies nothing again.
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!((rep.uploaded, rep.remaining), (0, 0));
        // The backup opens as a library (detaching) and its originals are intact.
        let copy = Library::open(out.join("L.photoapp")).unwrap();
        assert_eq!(
            copy.reader()
                .grid(photocore::db::Filter::All)
                .unwrap()
                .len(),
            3
        );
        let v = copy
            .verify_originals(&AtomicBool::new(false), &|_, _| {})
            .unwrap();
        assert_eq!(v.checked, 3);
        assert!(v.corrupt.is_empty() && v.unreadable.is_empty());
        assert_ne!(
            copy.reader().library_id().unwrap(),
            f.lib.reader().library_id().unwrap()
        );
        drop(copy);
        // Detached: the original no longer writes over it, and says so.
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(
            matches!(err.downcast_ref(), Some(BackupError::Detached)),
            "{err:#}"
        );
    }

    #[test]
    fn never_writes_into_a_folder_that_is_not_ours() {
        let f = fixture(1);
        let r = FakeRemote::default();
        r.files
            .lock()
            .unwrap()
            .insert("other.txt".into(), b"x".to_vec());
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(BackupError::NotEmpty)));
        assert_eq!(r.names("").len(), 1);
        // Marker of another library.
        let r = FakeRemote::default();
        let mut m = serde_json::json!({"format": 1, "kind": "mirror", "library_id": "other",
            "destination_id": "d", "writer": "w", "complete": true, "updated_at": 1, "app_version": "x"});
        r.files
            .lock()
            .unwrap()
            .insert(MARKER.into(), m.to_string().into_bytes());
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(matches!(
            err.downcast_ref(),
            Some(BackupError::OtherLibrary)
        ));
        // Newer format.
        m["format"] = 99.into();
        r.files
            .lock()
            .unwrap()
            .insert(MARKER.into(), m.to_string().into_bytes());
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(BackupError::TooNew)));
    }

    #[test]
    fn portable_names() {
        for ok in [
            "edits/12/IMG 1.tif",
            "edits/3/console.psd",
            "edits/1/COM10.tif",
            "edits/1/a.b.c",
            "edits/1/COM0x",
        ] {
            assert!(portable_name(ok), "{ok}");
        }
        for bad in [
            "edits/1/a?.tif",
            "edits/1/x\"y.tif",
            "edits/1/fine.",
            "edits/1/fine ",
            "edits/1/NUL.tif",
            "edits/1/com3",
            "edits/1/Lpt1.txt",
            "edits/1/a*b",
            "edits/1/CON.tar.gz",
            "edits/1/NUL.",
            "edits/1/AUX .tif",
        ] {
            assert!(!portable_name(bad), "{bad}");
        }
        // Only a refused name counts as "cannot be copied": disk full or
        // permission denied stay errors.
        let io = |k| anyhow::Error::from(std::io::Error::from(k)).context("put");
        assert!(is_name_refused(&io(std::io::ErrorKind::InvalidFilename)));
        assert!(is_name_refused(&io(std::io::ErrorKind::InvalidInput)));
        assert!(!is_name_refused(&io(std::io::ErrorKind::StorageFull)));
        assert!(!is_name_refused(&io(std::io::ErrorKind::PermissionDenied)));
    }

    #[test]
    fn a_copy_opened_as_library_mid_run_is_left_alone() {
        let f = fixture(3);
        let r = FakeRemote::default();
        // Detached right after the first write (the initial marker).
        r.detach_after_puts.store(1, Ordering::SeqCst);
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<BackupError>(),
            Some(BackupError::Detached)
        ));
        let files = r.files.lock().unwrap();
        assert!(!files.contains_key("library.db"), "catalog not written");
        let m: Marker = serde_json::from_slice(&files[MARKER]).unwrap();
        assert!(!m.complete, "final marker not written");
    }

    #[test]
    fn markers_without_a_number_are_still_ours() {
        let m: Marker = serde_json::from_value(serde_json::json!({"format": 1, "kind": "mirror", "library_id": "l",
            "destination_id": "d", "writer": "w", "complete": true, "updated_at": 1, "app_version": "x"}))
        .unwrap();
        assert_eq!(m.seq, 0);
    }

    #[test]
    fn a_copied_library_folder_needs_a_take_over() {
        let f = fixture(2);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        let seq = f.state.marker_seq(&f.dest.id).unwrap();
        assert!(seq >= 2);
        // The last marker write failed: it stays ours.
        f.state.set_marker_seq(&f.dest.id, seq + 1).unwrap();
        complete(go(&f, &r, Options::default()).unwrap());
        // A copy of the library folder (same `writer`) wrote afterwards: the
        // state here fell behind.
        let seq = f.state.marker_seq(&f.dest.id).unwrap();
        f.state.set_marker_seq(&f.dest.id, seq - 2).unwrap();
        let puts = r.puts.load(Ordering::SeqCst);
        assert!(matches!(
            go(&f, &r, Options::default()).unwrap(),
            Outcome::NeedsTakeOver { .. }
        ));
        assert_eq!(r.puts.load(Ordering::SeqCst), puts);
    }

    #[test]
    fn another_writer_needs_an_explicit_take_over() {
        let f = fixture(2);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        // Another installation writes to the same backup.
        let mut m: Marker = serde_json::from_slice(&r.files.lock().unwrap()[MARKER]).unwrap();
        m.writer = "other".into();
        r.files
            .lock()
            .unwrap()
            .insert(MARKER.into(), serde_json::to_vec(&m).unwrap());
        let puts = r.puts.load(Ordering::SeqCst);
        assert!(matches!(
            go(&f, &r, Options::default()).unwrap(),
            Outcome::NeedsTakeOver { .. }
        ));
        assert_eq!(
            r.puts.load(Ordering::SeqCst),
            puts,
            "no write without confirmation"
        );
        let rep = complete(
            go(
                &f,
                &r,
                Options {
                    take_over: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        // After the take-over everything is checked again, without uploading what is already there.
        assert_eq!((rep.uploaded, rep.adopted), (0, 2));
    }

    #[test]
    fn lost_state_adopts_identical_copies_and_replaces_bad_ones() {
        let f = fixture(3);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        // Local state lost; one copy on the destination damaged (same size,
        // different content).
        f.state.forget_all(&f.dest.id).unwrap();
        let bad = r.names("originals/")[0].clone();
        r.files.lock().unwrap().get_mut(&bad).unwrap()[0] ^= 0xff;
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!((rep.uploaded, rep.adopted), (1, 2));
        let mut fixed = Vec::new();
        r.get(&bad, &mut fixed).unwrap();
        let hash = bad.rsplit('/').next().unwrap();
        assert_eq!(fixed, std::fs::read(f.lib.store.path_for(hash)).unwrap());
    }

    #[test]
    fn interrupted_run_resumes_where_it_stopped() {
        let f = fixture(4);
        let r = FakeRemote::default();
        // marker + round catalog + 2 originals, then writing breaks.
        r.fail_after_puts.store(4, Ordering::SeqCst);
        assert!(go(&f, &r, Options::default()).is_err());
        let d = f.state.destination(&f.dest.id).unwrap().unwrap();
        assert_eq!(d.failures, 1);
        assert!(d.last_error.is_some());
        assert_eq!(r.names("originals/").len(), 2);
        assert!(!r.has("library.db"));
        r.fail_after_puts.store(0, Ordering::SeqCst);
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.uploaded, 2);
        assert!(r.has("library.db"));
        let m: Marker = serde_json::from_slice(&r.files.lock().unwrap()[MARKER]).unwrap();
        assert!(m.complete);
    }

    #[test]
    fn a_bad_write_is_caught_and_not_recorded() {
        let f = fixture(2);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        photo(&f.src, "new.png", 200);
        import::import_folder(&f.lib, &f.src, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let before = r.names("originals/");
        // In the round: marker (the day's catalog is already there), then the
        // new original, which arrives damaged on the destination.
        let p = r.puts.load(Ordering::SeqCst);
        r.corrupt_put_at.store(p + 2, Ordering::SeqCst);
        assert!(go(&f, &r, Options::default()).is_err());
        assert_eq!(r.names("originals/"), before, "no wrong original stays");
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.uploaded, 1);
    }

    /// An original marked as gone and back in the catalog loses the mark
    /// before the new catalog reaches `backups/`, even if the round then
    /// stops: otherwise a kept catalog would name it while the old mark
    /// allows its deletion.
    #[test]
    fn returned_original_loses_its_mark_even_if_the_run_stops() {
        let f = fixture(3);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        let name = f
            .state
            .objects(&f.dest.id)
            .unwrap()
            .into_keys()
            .find(|n| n.starts_with("originals/"))
            .unwrap();
        f.state
            .set_missing(&f.dest.id, std::slice::from_ref(&name), Some(1))
            .unwrap();
        // Catalog changed (full round); after the marker every write fails,
        // so the round stops before the deletions.
        let ids = f.lib.reader().library_ids().unwrap();
        f.lib.db().trash(&ids[..1], Some(now())).unwrap();
        r.fail_after_puts
            .store(r.puts.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
        assert!(go(&f, &r, Options::default()).is_err());
        let o = f.state.objects(&f.dest.id).unwrap().remove(&name).unwrap();
        assert_eq!(o.missing_since, None);
    }

    #[test]
    fn snapshot_names_include_icloud_placeholders() {
        let t = parse_snapshot_name("library-20261214T101500Z.db").unwrap();
        assert_eq!(
            parse_snapshot_name(".library-20261214T101500Z.db.icloud"),
            Some(t)
        );
        assert_eq!(parse_snapshot_name(".library-20261214T101500Z.db"), None);
        assert_eq!(
            parse_snapshot_name("library-20261214T101500Z 2.db"),
            Some(t)
        );
        assert_eq!(parse_snapshot_name("library-20261214T101500Z x.db"), None);
        assert_eq!(parse_snapshot_name("library-broken.db"), None);
    }

    /// A catalog dated after the clock (moved clock, catalog from another
    /// computer) may name the file: the missing mark is never before it.
    #[test]
    fn missing_mark_is_never_before_an_existing_catalog() {
        let f = fixture(3);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        let ahead = now() + 90 * 86_400;
        let name = format!(
            "backups/{}",
            snapshot_name(chrono::DateTime::from_timestamp(ahead, 0).unwrap())
        );
        r.put(&name, &mut &b"catalog"[..]).unwrap();
        let ids = f.lib.reader().library_ids().unwrap();
        purge(&f, &ids[..1]);
        complete(go(&f, &r, Options::default()).unwrap());
        let marks: Vec<i64> = f
            .state
            .objects(&f.dest.id)
            .unwrap()
            .values()
            .filter_map(|o| o.missing_since)
            .collect();
        assert_eq!(marks, vec![ahead]);
    }

    /// Deletes permanently (going through the trash, as in the app).
    fn purge(f: &Fixture, ids: &[i64]) {
        f.lib.db().trash(ids, Some(now())).unwrap();
        assert_eq!(f.lib.purge(ids).unwrap().0, ids.len());
    }

    #[test]
    fn deletions_wait_30_days_and_mass_deletions_need_confirmation() {
        let f = fixture(30);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(r.names("originals/").len(), 30);
        // A permanently deleted photo: marked, not deleted.
        let ids = f.lib.reader().library_ids().unwrap();
        purge(&f, &ids[..1]);
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!((rep.deleted, rep.held_deletes), (0, 0));
        assert_eq!(r.names("originals/").len(), 30);
        // After 30 days it also disappears from the backup.
        let objs = f.state.objects(&f.dest.id).unwrap();
        let gone: Vec<String> = objs
            .iter()
            .filter(|(_, o)| o.missing_since.is_some())
            .map(|(n, _)| n.clone())
            .collect();
        assert_eq!(gone.len(), 1);
        let missing = now() - DELETE_AFTER_SECS - 1;
        f.state
            .set_missing(&f.dest.id, &gone, Some(missing))
            .unwrap();
        // An expired copy that cannot be removed does not fail the round: it
        // stays recorded and is retried.
        r.fail_deletes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.deleted, 0);
        assert_eq!(r.names("originals/").len(), 30);
        assert_eq!(rep.failed, 0);
        assert!(f
            .state
            .objects(&f.dest.id)
            .unwrap()
            .get(&gone[0])
            .is_some_and(|o| o.missing_since.is_some()));
        r.fail_deletes
            .store(false, std::sync::atomic::Ordering::SeqCst);
        // A kept catalog from before the disappearance still names it: as
        // long as it stays, the copy is not deleted.
        let old = format!(
            "backups/{}",
            snapshot_name(chrono::DateTime::from_timestamp(missing - 86_400, 0).unwrap())
        );
        r.put(&old, &mut &b"catalog"[..]).unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.deleted, 0);
        assert_eq!(r.names("originals/").len(), 30);
        r.delete(&old).unwrap();
        // No valid catalog in `backups/` (destination touched from outside):
        // deletions are postponed.
        let kept = r.names("backups/");
        for n in &kept {
            r.delete(n).unwrap();
        }
        r.put("backups/library-broken.db", &mut &b"x"[..]).unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert!(rep.quick, "catalog unchanged: short round, without step 5");
        assert_eq!(rep.deleted, 0);
        assert_eq!(r.names("originals/").len(), 30);
        r.delete("backups/library-broken.db").unwrap();
        let fresh = format!("backups/{}", snapshot_name(chrono::Utc::now()));
        r.put(&fresh, &mut &b"catalog"[..]).unwrap();
        // Catalog listing unreadable: the round stops and nothing is
        // deleted; the next one is full (the short one would not mark the
        // gone originals) and, with a kept catalog newer than the
        // disappearance, deletes.
        r.fail_list.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(go(&f, &r, Options::default()).is_err());
        r.fail_list
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(r.names("originals/").len(), 30);
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert!(!rep.quick);
        assert_eq!(rep.deleted, 1);
        assert_eq!(r.names("originals/").len(), 29);
        // Many deletions in one round: nothing without confirmation.
        let ids = f.lib.reader().library_ids().unwrap();
        purge(&f, &ids[..21]);
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.held_deletes, 21);
        assert_eq!(
            f.state
                .destination(&f.dest.id)
                .unwrap()
                .unwrap()
                .pending_deletes,
            21
        );
        assert!(f
            .state
            .objects(&f.dest.id)
            .unwrap()
            .values()
            .all(|o| o.missing_since.is_none()));
        let rep = complete(
            go(
                &f,
                &r,
                Options {
                    confirm_deletes: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        assert_eq!(rep.held_deletes, 0);
        assert_eq!(
            f.state
                .destination(&f.dest.id)
                .unwrap()
                .unwrap()
                .pending_deletes,
            0
        );
        assert_eq!(r.names("originals/").len(), 29, "marked, not deleted yet");
    }

    #[test]
    fn damaged_originals_are_not_copied_and_block_deletions() {
        let f = fixture(3);
        let r = FakeRemote::default();
        // A damaged original on the library disk.
        let (h, _) = f.lib.reader().blobs().unwrap()[0].clone();
        let p = f.lib.store.path_for(&h);
        let mut b = std::fs::read(&p).unwrap();
        let last = b.len() - 1;
        b[last] ^= 0x55;
        std::fs::write(&p, b).unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.damaged, vec![h.clone()]);
        assert_eq!(rep.uploaded, 2);
        assert!(!r.has(&original_name(&h)));
        let dmg = f.lib.reader().damaged_hashes().unwrap();
        assert_eq!(dmg, vec![(h, Damage::Corrupt)]);
    }

    #[test]
    fn damaged_originals_leave_the_copy_not_up_to_date() {
        let f = fixture(2);
        let r = FakeRemote::default();
        let (h, _) = f.lib.reader().blobs().unwrap()[0].clone();
        let p = f.lib.store.path_for(&h);
        // Truncated: the size no longer matches the catalog.
        let b = std::fs::read(&p).unwrap();
        std::fs::write(&p, &b[..b.len() / 2]).unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.damaged, vec![h]);
        assert!(!rep.is_complete());
        let d = f.state.destination(&f.dest.id).unwrap().unwrap();
        assert_eq!(
            (d.last_ok, d.last_error.as_deref(), d.failures),
            (None, Some("damaged"), 0)
        );
        let m: Marker = serde_json::from_slice(&r.files.lock().unwrap()[MARKER]).unwrap();
        assert!(!m.complete);
    }

    #[test]
    fn a_vanished_copy_is_not_redone_without_confirmation() {
        let f = fixture(2);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        // In place of the backup, an empty folder (disk unplugged and mount
        // point left behind).
        r.files.lock().unwrap().clear();
        let puts = r.puts.load(Ordering::SeqCst);
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(
            matches!(err.downcast_ref(), Some(BackupError::Missing)),
            "{err:#}"
        );
        assert_eq!(r.puts.load(Ordering::SeqCst), puts, "nothing written");
        // A take-over does not count as "redo from scratch".
        let opts = Options {
            take_over: true,
            ..Default::default()
        };
        let err = go(&f, &r, opts).unwrap_err();
        assert!(
            matches!(err.downcast_ref(), Some(BackupError::Missing)),
            "{err:#}"
        );
        let opts = Options {
            restart: true,
            ..Default::default()
        };
        let rep = complete(go(&f, &r, opts).unwrap());
        assert_eq!(rep.uploaded, 2);
    }

    #[test]
    fn icloud_placeholders_count_as_present_on_cloud_destinations() {
        let f = fixture(2);
        f.state.set_cloud(&f.dest.id, true).unwrap();
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        // An original evicted from the disk by iCloud: the placeholder stays.
        let name = {
            let files = r.files.lock().unwrap();
            files
                .keys()
                .find(|n| n.starts_with("originals/"))
                .unwrap()
                .clone()
        };
        {
            let mut files = r.files.lock().unwrap();
            files.remove(&name);
            files.insert(icloud_placeholder(&name).unwrap(), b"x".to_vec());
        }
        f.state.set_checked(&f.dest.id, 0).unwrap();
        let puts = r.puts.load(Ordering::SeqCst);
        complete(go(&f, &r, Options::default()).unwrap());
        assert!(!r.has(&name), "not uploaded again");
        assert!(
            r.puts.load(Ordering::SeqCst) - puts <= 2,
            "only catalog and marker"
        );
    }

    #[test]
    fn a_detached_copy_is_left_alone_even_with_the_old_marker() {
        // Current name, and the one written up to 0.1.9.
        for detached in photocore::library::BACKUP_MARKERS_DETACHED {
            let f = fixture(1);
            let r = FakeRemote::default();
            complete(go(&f, &r, Options::default()).unwrap());
            // Backup opened as a library: marker not renamed, "detached"
            // written next to it.
            r.files
                .lock()
                .unwrap()
                .insert(detached.to_string(), b"{}".to_vec());
            let puts = r.puts.load(Ordering::SeqCst);
            let err = go(&f, &r, Options::default()).unwrap_err();
            assert!(
                matches!(err.downcast_ref(), Some(BackupError::Detached)),
                "{detached}: {err:#}"
            );
            assert_eq!(r.puts.load(Ordering::SeqCst), puts, "nothing written");
        }
    }

    #[test]
    fn a_quick_run_is_not_made_without_the_catalog_on_the_destination() {
        let f = fixture(2);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        assert!(complete(go(&f, &r, Options::default()).unwrap()).quick);
        r.files.lock().unwrap().remove("library.db");
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert!(!rep.quick);
        assert!(r.has("library.db"));
    }

    #[test]
    fn an_unchanged_library_makes_a_quick_run() {
        let f = fixture(3);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        let puts = r.puts.load(Ordering::SeqCst);
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert!(rep.quick && rep.is_complete());
        assert_eq!(
            r.puts.load(Ordering::SeqCst),
            puts,
            "nothing uploaded again"
        );
        assert!(f
            .state
            .destination(&f.dest.id)
            .unwrap()
            .unwrap()
            .last_ok
            .is_some());
        // A new photo: full round, with only the new original.
        photo(&f.src, "new.png", 90);
        import::import_folder(&f.lib, &f.src, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert!(!rep.quick);
        assert_eq!(rep.uploaded, 1);
        // Copies made in batches, with the barrier before recording them.
        assert!(r.barriers.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn files_lost_on_the_destination_are_copied_again() {
        let f = fixture(3);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        let lost = r.names("originals/")[0].clone();
        r.files.lock().unwrap().remove(&lost);
        // The check is done once a day.
        f.state
            .set_checked(&f.dest.id, now() - CHECK_EVERY_SECS - 1)
            .unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert!(!rep.quick);
        assert_eq!(rep.uploaded, 1);
        assert!(r.has(&lost));
    }

    #[test]
    fn a_copy_whose_original_is_still_on_disk_is_never_deleted() {
        let f = fixture(2);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        // The catalog no longer names an original (restore of an older
        // catalog), but the file is still on the disk.
        let (h, _) = f.lib.reader().blobs().unwrap()[0].clone();
        f.lib
            .db()
            .execute_raw(&format!("DELETE FROM assets WHERE hash='{h}'; "))
            .unwrap();
        f.lib
            .db()
            .execute_raw(&format!("DELETE FROM blobs WHERE hash='{h}'"))
            .unwrap();
        assert!(f.lib.store.path_for(&h).exists());
        complete(go(&f, &r, Options::default()).unwrap());
        let o = &f.state.objects(&f.dest.id).unwrap()[&original_name(&h)];
        assert_eq!(o.missing_since, None);
    }

    #[test]
    fn an_unfinished_mirror_does_not_open_as_a_library() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Copy.photoapp");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(MARKER), b"{}").unwrap();
        assert!(Library::open(&root).is_err());
        assert!(!root.join("library.db").exists());
    }

    #[test]
    fn cancel_stops_between_files() {
        let f = fixture(3);
        let r = FakeRemote::default();
        let cancel = AtomicBool::new(false);
        let mut seen = 0;
        let out = run(
            &f.lib,
            &f.state,
            &f.dest,
            &r,
            Options::default(),
            &cancel,
            &mut |p| {
                if p.phase == Phase::Originals {
                    seen += 1;
                    if seen == 2 {
                        cancel.store(true, Ordering::SeqCst);
                    }
                }
            },
        )
        .unwrap();
        assert!(matches!(out, Outcome::Cancelled(_)));
        assert!(!r.has("library.db"));
        // Cancelling is not a destination error.
        assert_eq!(
            f.state.destination(&f.dest.id).unwrap().unwrap().failures,
            0
        );
    }

    #[test]
    fn snapshot_retention_keeps_daily_then_weekly() {
        let day = 86_400;
        let now = 100 * day;
        let mk = |t: i64| snapshot_name(chrono::DateTime::from_timestamp(t, 0).unwrap());
        let mut names = vec![];
        // Two a day for 60 days.
        for d in 0..60 {
            names.push(mk(now - d * day));
            names.push(mk(now - d * day - 3600));
        }
        names.push("other.txt".into());
        let pruned = snapshots_to_prune(&names, now);
        let kept: Vec<_> = names
            .iter()
            .filter(|n| !pruned.contains(n) && n.ends_with(".db"))
            .collect();
        // The latest, one a day for 7 days, one a week up to 6 weeks.
        assert!(kept.contains(&&mk(now)));
        assert!(kept.len() >= 7 && kept.len() <= 7 + 7 + 1, "{}", kept.len());
        assert!(!pruned.contains(&"other.txt".to_string()));
        assert!(pruned.contains(&mk(now - 59 * day)));
        // Two on the same day: only the latest stays.
        let same = vec![mk(now - 3600), mk(now - 3660)];
        assert_eq!(snapshots_to_prune(&same, now), vec![mk(now - 3660)]);
    }

    // --- Repository format (S3, encrypted folder) ---

    fn go_as(f: &Fixture, l: &Layout, r: &dyn Remote, opts: Options) -> Result<Outcome> {
        run_with(
            &f.lib,
            &f.state,
            &f.dest,
            l,
            r,
            opts,
            &AtomicBool::new(false),
            &mut |_| {},
        )
    }

    /// Hashes of the test library's originals.
    fn hashes(f: &Fixture) -> Vec<String> {
        let db = f.lib.reader();
        db.library_ids()
            .unwrap()
            .into_iter()
            .map(|id| db.asset_hash(id).unwrap().unwrap())
            .collect()
    }

    /// Encrypted repository with its identity (the recovery key).
    fn encrypted() -> (Layout, age::x25519::Identity) {
        let (k, id) = crate::crypto::Keys::generate();
        (Layout::Repository(Some(k)), id)
    }

    /// Sets up the encrypted destination as the configuration does.
    fn init(f: &Fixture, l: &Layout, id: &age::x25519::Identity, r: &dyn Remote) {
        let Layout::Repository(Some(k)) = l else {
            panic!("not encrypted")
        };
        let pw = age::secrecy::SecretString::from("a long password".to_string());
        let protected = crate::crypto::protect_identity(id, &pw).unwrap();
        crate::layout::init_repository(
            r,
            &f.lib.reader().library_id().unwrap(),
            &f.dest.id,
            &f.state.writer().unwrap(),
            Some((k, &protected)),
        )
        .unwrap();
    }

    fn decrypt_all(data: &[u8], id: &age::x25519::Identity) -> Vec<u8> {
        let mut out = Vec::new();
        crate::crypto::decrypt(Box::new(data), id)
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    #[test]
    fn encrypted_repository_hides_names_and_restores_byte_for_byte() {
        let f = fixture(3);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!((rep.uploaded, rep.remaining), (3, 0));
        assert!(r.has(crate::layout::REPOSITORY));
        assert!(!r.has("library.db") && !r.has(MARKER));
        assert_eq!(r.names("originals/").len(), 0);
        let blobs = r.names("blobs/");
        assert_eq!(blobs.len(), 3);
        // Every original is found from its hash (with the key), the name does
        // not reveal it, and the decrypted bytes are the stored ones.
        for h in hashes(&f) {
            let name = l.blob_name(&h);
            assert!(!name.contains(&h));
            let data = r.files.lock().unwrap()[&name].clone();
            assert_eq!(
                decrypt_all(&data, &id),
                std::fs::read(f.lib.store.path_for(&h)).unwrap()
            );
        }
        // Authenticated manifest pointing to catalog and index, with their
        // hashes.
        let head = l.read_head(&r).unwrap().unwrap();
        assert!(head.complete && head.mac.is_some());
        let cat = head.catalog.clone().unwrap();
        let cat_bytes = r.files.lock().unwrap()[&cat].clone();
        assert_eq!(
            head.catalog_hash.as_deref(),
            Some(blake3::hash(&cat_bytes).to_hex().as_str())
        );
        let db = zstd::decode_all(&decrypt_all(&cat_bytes, &id)[..]).unwrap();
        assert!(db.starts_with(b"SQLite format 3"));
        let idx = head.index.clone().unwrap();
        let idx_bytes = r.files.lock().unwrap()[&idx].clone();
        let index: Index =
            serde_json::from_slice(&zstd::decode_all(&decrypt_all(&idx_bytes, &id)[..]).unwrap())
                .unwrap();
        assert_eq!(index.objects.len(), 3);
        assert!(index
            .objects
            .iter()
            .all(|o| o.plain.as_deref().is_some_and(is_valid_hash)));
        // Another round without changes is short and writes nothing.
        let puts = r.puts.load(Ordering::SeqCst);
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert!(rep.quick);
        assert_eq!(r.puts.load(Ordering::SeqCst), puts);
    }

    #[test]
    fn an_encrypted_repository_is_never_created_without_its_key() {
        let f = fixture(1);
        let r = FakeRemote::default();
        let (l, _) = encrypted();
        let err = go_as(&f, &l, &r, Options::default()).unwrap_err();
        assert_eq!(error_code(&err), "needs_setup");
        assert!(r.names("").is_empty(), "nothing written");
    }

    #[test]
    fn a_tampered_manifest_or_another_key_stops_the_run() {
        let f = fixture(2);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        // Whoever writes to the destination without the key cannot pass off a
        // manifest of their own.
        let m = r.names("manifest/").pop().unwrap();
        let mut data = r.files.lock().unwrap()[&m].clone();
        let text = String::from_utf8(data.clone())
            .unwrap()
            .replace("\"complete\": true", "\"complete\": false");
        assert_ne!(text.as_bytes(), &data[..]);
        data = text.into_bytes();
        r.files.lock().unwrap().insert(m.clone(), data);
        let err = go_as(&f, &l, &r, Options::default()).unwrap_err();
        assert_eq!(error_code(&err), "bad_marker");
        // Another key (or none) for the same destination: nothing is written.
        let (other, _) = encrypted();
        let puts = r.puts.load(Ordering::SeqCst);
        for l2 in [other, Layout::Repository(None)] {
            let err = go_as(&f, &l2, &r, Options::default()).unwrap_err();
            assert_eq!(error_code(&err), "key_changed");
        }
        assert_eq!(r.puts.load(Ordering::SeqCst), puts);
    }

    #[test]
    fn repository_with_lost_state_adopts_without_uploading_again() {
        let f = fixture(3);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        // Local state lost: the manifest is still ours, objects are
        // recognized by name (which comes from the local key).
        f.state.forget_all(&f.dest.id).unwrap();
        let blobs_before = r.names("blobs/");
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!((rep.uploaded, rep.adopted), (0, 3));
        assert_eq!(r.names("blobs/"), blobs_before);
        // A truncated object is not adopted: it is uploaded again.
        f.state.forget_all(&f.dest.id).unwrap();
        let bad = blobs_before[0].clone();
        r.files.lock().unwrap().get_mut(&bad).unwrap().truncate(10);
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!((rep.uploaded, rep.adopted), (1, 2));
    }

    #[test]
    fn repository_deletions_follow_the_same_rules() {
        let f = fixture(6);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        let ids = f.lib.reader().library_ids().unwrap();
        purge(&f, &ids[..1]);
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!(rep.deleted, 0);
        assert_eq!(r.names("blobs/").len(), 6);
        let gone: Vec<String> = f
            .state
            .objects(&f.dest.id)
            .unwrap()
            .into_iter()
            .filter(|(_, o)| o.missing_since.is_some())
            .map(|(n, _)| n)
            .collect();
        assert_eq!(gone.len(), 1);
        // Expired, but a kept catalog older than the mark may name it: it
        // stays.
        let old = now() - DELETE_AFTER_SECS - 1;
        f.state.set_missing(&f.dest.id, &gone, Some(old)).unwrap();
        let older = format!(
            "catalog/{}",
            snapshot_name_as(
                chrono::DateTime::from_timestamp(old - 86_400, 0).unwrap(),
                l.snapshot_suffix()
            )
        );
        r.files.lock().unwrap().insert(older.clone(), b"x".to_vec());
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!(rep.deleted, 0);
        assert_eq!(r.names("blobs/").len(), 6);
        // With that catalog removed, all are after the mark: it is deleted.
        r.files.lock().unwrap().remove(&older);
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!(rep.deleted, 1);
        assert_eq!(r.names("blobs/").len(), 5);
    }

    #[test]
    fn repository_on_disk_and_unencrypted_repository() {
        let f = fixture(2);
        let out = f._dir.path().join("Disk");
        std::fs::create_dir_all(&out).unwrap();
        // Encrypted folder.
        let r = FsRemote::new(out.join("encrypted"));
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert!(out
            .join("encrypted")
            .join(crate::layout::REPOSITORY)
            .is_file());
        // Not encrypted (explicit choice): the blobs are the stored bytes.
        let f2 = fixture(2);
        let r2 = FakeRemote::default();
        let plain = Layout::Repository(None);
        complete(go_as(&f2, &plain, &r2, Options::default()).unwrap());
        for h in hashes(&f2) {
            assert_eq!(
                r2.files.lock().unwrap()[&plain.blob_name(&h)],
                std::fs::read(f2.lib.store.path_for(&h)).unwrap()
            );
        }
        assert!(l.read_head(&r).unwrap().unwrap().mac.is_some());
        assert!(plain.read_head(&r2).unwrap().unwrap().mac.is_none());
    }

    #[test]
    fn encrypted_repository_on_s3() {
        let Some(r) = crate::s3::test_remote("engine") else {
            eprintln!("test S3 not configured: test skipped");
            return;
        };
        let f = fixture(4);
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!((rep.uploaded, rep.remaining), (4, 0));
        for h in hashes(&f) {
            let mut data = Vec::new();
            r.get(&l.blob_name(&h), &mut data).unwrap();
            assert_eq!(
                decrypt_all(&data, &id),
                std::fs::read(f.lib.store.path_for(&h)).unwrap()
            );
        }
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert!(rep.quick);
        // State lost: everything is recognized without uploading again.
        f.state.forget_all(&f.dest.id).unwrap();
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!((rep.uploaded, rep.adopted), (0, 4));
        // Restore from S3 into a new folder.
        let target = f._dir.path().join("Restore");
        let rep = restore_into(&r, &password(), &target);
        assert_eq!((rep.originals, rep.failed.len()), (4, 0));
        assert_restored(&f, &target);
    }

    // --- Restore ---

    fn password() -> crate::restore::Credential {
        crate::restore::Credential::Password(age::secrecy::SecretString::from(
            "a long password".to_string(),
        ))
    }

    fn restore_into(
        r: &dyn Remote,
        c: &crate::restore::Credential,
        target: &Path,
    ) -> crate::restore::Report {
        let src = crate::restore::open(r, Some(c), None).unwrap();
        crate::restore::restore(r, &src, target, &AtomicBool::new(false), &mut |_| {}).unwrap()
    }

    /// The restored folder is a library with the same originals, byte for
    /// byte, and the same id.
    fn assert_restored(f: &Fixture, target: &Path) {
        assert!(!target.join(crate::restore::WORK_DIR).exists());
        let lib = Library::open(target).unwrap();
        assert_eq!(
            lib.reader().library_id().unwrap(),
            f.lib.reader().library_id().unwrap()
        );
        let mut a = hashes(f);
        let mut b: Vec<String> = {
            let db = lib.reader();
            db.library_ids()
                .unwrap()
                .into_iter()
                .map(|id| db.asset_hash(id).unwrap().unwrap())
                .collect()
        };
        a.sort();
        b.sort();
        assert_eq!(a, b);
        for h in &a {
            assert_eq!(
                std::fs::read(lib.store.path_for(h)).unwrap(),
                std::fs::read(f.lib.store.path_for(h)).unwrap()
            );
        }
    }

    #[test]
    fn encrypted_repository_restores_with_password_or_recovery_key() {
        let f = fixture(3);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        // Wrong password or key: nothing.
        let wrong = crate::restore::Credential::Password(age::secrecy::SecretString::from(
            "another password".to_string(),
        ));
        assert_eq!(
            error_code(&crate::restore::open(&r, Some(&wrong), None).err().unwrap()),
            "wrong_password"
        );
        assert_eq!(
            error_code(&crate::restore::open(&r, None, None).err().unwrap()),
            "wrong_password"
        );
        let (_, other) = crate::crypto::Keys::generate();
        let other = crate::connect::recovery_file(&other, "x");
        let other = crate::restore::Credential::RecoveryKey(other);
        assert_eq!(
            error_code(&crate::restore::open(&r, Some(&other), None).err().unwrap()),
            "wrong_password"
        );
        // Configured destination: the backup must declare the pinned key.
        let (stranger, _) = crate::crypto::Keys::generate();
        assert_eq!(
            error_code(
                &crate::restore::open(&r, Some(&password()), Some(&stranger.recipient()))
                    .err()
                    .unwrap()
            ),
            "key_changed"
        );
        let Layout::Repository(Some(k)) = &l else {
            unreachable!()
        };
        assert!(crate::restore::open(&r, Some(&password()), Some(&k.recipient())).is_ok());
        // With the password.
        let t1 = f._dir.path().join("R1");
        let rep = restore_into(&r, &password(), &t1);
        assert_eq!((rep.originals, rep.missing, rep.failed.len()), (3, 0, 0));
        assert!(rep.bytes > 0 && !rep.cancelled);
        assert_restored(&f, &t1);
        // With the recovery key file, as it was saved.
        let t2 = f._dir.path().join("R2");
        let key =
            crate::restore::Credential::RecoveryKey(crate::connect::recovery_file(&id, "Test"));
        restore_into(&r, &key, &t2);
        assert_restored(&f, &t2);
        // Never into a folder with other files, nor over a library.
        let err = crate::restore::restore(
            &r,
            &crate::restore::open(&r, Some(&password()), None).unwrap(),
            &t1,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(error_code(&err), "not_empty");
    }

    #[test]
    fn interrupted_restore_resumes_and_bad_bytes_are_refused() {
        let f = fixture(4);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        let src = crate::restore::open(&r, Some(&password()), None).unwrap();
        let target = f._dir.path().join("R");
        // Cancelled after the first original.
        let cancel = AtomicBool::new(false);
        let rep = crate::restore::restore(&r, &src, &target, &cancel, &mut |p| {
            if p.phase == crate::restore::Phase::Originals && p.done == 1 {
                cancel.store(true, Ordering::SeqCst);
            }
        })
        .unwrap();
        assert!(rep.cancelled);
        assert!(target.join(crate::restore::WORK_DIR).exists());
        // A tampered original on the destination: not written, the others are.
        let bad = l.blob_name(&hashes(&f)[3]);
        r.files.lock().unwrap().get_mut(&bad).unwrap()[200] ^= 1;
        let puts = r.puts.load(Ordering::SeqCst);
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        assert_eq!(rep.failed, vec![hashes(&f)[3].clone()]);
        assert_eq!(rep.originals, 3);
        // Restore never writes to the destination.
        assert_eq!(r.puts.load(Ordering::SeqCst), puts);
        // Still to resume; with the backup fixed it finishes.
        assert!(target.join(crate::restore::WORK_DIR).exists());
        r.files.lock().unwrap().get_mut(&bad).unwrap()[200] ^= 1;
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        assert_eq!((rep.originals, rep.failed.len()), (4, 0));
        assert_restored(&f, &target);
    }

    #[test]
    fn a_tampered_index_or_catalog_is_refused() {
        let f = fixture(2);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        let head = l.read_head(&r).unwrap().unwrap();
        let cat = head.catalog.unwrap();
        r.files.lock().unwrap().get_mut(&cat).unwrap()[300] ^= 1;
        let src = crate::restore::open(&r, Some(&password()), None).unwrap();
        let target = f._dir.path().join("R");
        assert!(
            crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {})
                .is_err()
        );
        assert!(!target.join("library.db").exists());
        let idx = head.index.unwrap();
        r.files.lock().unwrap().get_mut(&idx).unwrap()[100] ^= 1;
        assert!(crate::restore::open(&r, Some(&password()), None).is_err());
    }

    #[test]
    fn edits_changed_in_a_quick_run_are_in_the_restored_library() {
        let f = fixture(2);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        let edits = f.lib.root.join("edits");
        std::fs::create_dir_all(&edits).unwrap();
        std::fs::write(edits.join("a.tif"), b"first version").unwrap();
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        // The editor rewrites the working copy: the catalog does not change,
        // the round is short.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(edits.join("a.tif"), b"second version, a bit longer").unwrap();
        std::fs::write(edits.join("b.tif"), b"new").unwrap();
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert!(rep.quick);
        let target = f._dir.path().join("R");
        let rep = restore_into(&r, &password(), &target);
        assert!(rep.failed.is_empty(), "{:?}", rep.failed);
        assert_eq!(rep.edits, 2);
        assert_eq!(
            std::fs::read(target.join("edits").join("a.tif")).unwrap(),
            b"second version, a bit longer"
        );
        assert_eq!(
            std::fs::read(target.join("edits").join("b.tif")).unwrap(),
            b"new"
        );
    }

    #[test]
    fn a_quick_run_that_cannot_write_the_index_makes_the_next_run_full() {
        use std::sync::atomic::Ordering;
        let f = fixture(2);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        let edits = f.lib.root.join("edits");
        std::fs::create_dir_all(&edits).unwrap();
        std::fs::write(edits.join("a.tif"), b"first").unwrap();
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(edits.join("a.tif"), b"second version").unwrap();
        // The working copy arrives, the index does not.
        r.fail_after_puts
            .store(r.puts.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
        assert!(go_as(&f, &l, &r, Options::default()).is_err());
        r.fail_after_puts.store(0, Ordering::SeqCst);
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert!(!rep.quick, "after an unwritten index the round is full");
        let target = f._dir.path().join("R");
        let rep = restore_into(&r, &password(), &target);
        assert!(rep.failed.is_empty(), "{:?}", rep.failed);
        assert_eq!(
            std::fs::read(target.join("edits").join("a.tif")).unwrap(),
            b"second version"
        );
    }

    #[cfg(unix)]
    #[test]
    fn verify_never_deletes_an_original_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture(2);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        let target = f._dir.path().join("R");
        let src = crate::restore::open(&r, Some(&password()), None).unwrap();
        // First attempt cancelled after the catalog and the originals: the
        // resume finds the files in place and verifies them.
        let cancel = AtomicBool::new(false);
        let rep = crate::restore::restore(&r, &src, &target, &cancel, &mut |p| {
            if p.phase == crate::restore::Phase::Verify {
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        })
        .unwrap();
        assert!(rep.cancelled);
        let h = hashes(&f).remove(0);
        let path = target.join("originals").join(&h[..2]).join(&h);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            // Running as root: permissions do not stop reading.
            return;
        }
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(rep.failed, vec![h.clone()]);
        assert!(path.exists(), "an unreadable file is not deleted");
        // Wrong bytes instead are: the next attempt downloads it again.
        std::fs::write(
            &path,
            vec![0u8; std::fs::metadata(&path).unwrap().len() as usize],
        )
        .unwrap();
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        assert_eq!(rep.failed, vec![h.clone()]);
        assert!(!path.exists());
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        assert!(rep.failed.is_empty());
        assert_restored(&f, &target);
    }

    #[test]
    fn a_restore_stops_when_the_destination_goes_away() {
        use std::sync::atomic::Ordering;
        let f = fixture(3);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        let src = crate::restore::open(&r, Some(&password()), None).unwrap();
        let target = f._dir.path().join("R");
        // The destination disappears after the catalog: restore stops
        // instead of failing the originals one by one.
        let err = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |p| {
            if p.phase == crate::restore::Phase::Originals {
                r.offline.store(true, Ordering::SeqCst);
            }
        })
        .unwrap_err();
        assert_eq!(error_code(&err), "unreachable");
        // Once back, it resumes in the same folder.
        r.offline.store(false, Ordering::SeqCst);
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        assert!(rep.failed.is_empty());
        assert_restored(&f, &target);
    }

    #[test]
    fn unencrypted_repository_restores_without_password() {
        let f = fixture(2);
        let r = FakeRemote::default();
        let l = Layout::Repository(None);
        crate::layout::init_repository(
            &r,
            &f.lib.reader().library_id().unwrap(),
            &f.dest.id,
            &f.state.writer().unwrap(),
            None,
        )
        .unwrap();
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        // With a password, or with a locally pinned key, an unencrypted
        // backup is refused (someone may have removed the key).
        assert_eq!(
            error_code(
                &crate::restore::open(&r, Some(&password()), None)
                    .err()
                    .unwrap()
            ),
            "not_encrypted"
        );
        let (k, _) = crate::crypto::Keys::generate();
        assert_eq!(
            error_code(
                &crate::restore::open(&r, None, Some(&k.recipient()))
                    .err()
                    .unwrap()
            ),
            "not_encrypted"
        );
        let src = crate::restore::open(&r, None, None).unwrap();
        assert!(!src.summary().encrypted);
        let target = f._dir.path().join("R");
        crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_restored(&f, &target);
    }
}
