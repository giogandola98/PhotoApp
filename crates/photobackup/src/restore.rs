//! Restore from a backup in repository format (encrypted folder, S3) into a
//! new, empty folder, or one holding an interrupted restore of the same
//! library: never inside an existing library. The mirror does not go through
//! here: it is already a library that opens.
//!
//! The destination is not trusted. Every downloaded byte is compared with the
//! fingerprint written in the manifest (authenticated, if the backup is
//! encrypted) or in the index the manifest references; the catalog is
//! checked before opening it as a library; names and paths are checked
//! before writing; at the end every original is verified against its hash.
//!
//! An interrupted restore resumes: the folder keeps a marker
//! (`.photoapp-restore/`) and originals already written with the right size
//! are not downloaded again (they are still verified at the end). If the
//! backup has done more runs in the meantime, the catalog and working copies
//! are downloaded again from the new manifest.

use crate::crypto::{self, Keys};
use crate::engine::{BackupError, Index, IndexEntry, Marker};
use crate::layout::{self, Layout};
use crate::remote::{check_rel, Remote};
use age::secrecy::{ExposeSecret, SecretString};
use anyhow::{bail, Context, Result};
use photocore::store::{is_valid_hash, BlobStore, Codec};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Working folder inside the restore folder (removed at the end).
pub const WORK_DIR: &str = ".photoapp-restore";
/// Marker of the restore in progress: library and manifest of the backup.
const WORK_MARKER: &str = "restore.json";
/// Caps on downloaded and decompressed bytes: a hostile catalog or index
/// must not fill the disk or the memory (the manifest only gives its
/// fingerprint).
const CATALOG_MAX: u64 = 16 << 30;
const INDEX_MAX: u64 = 1 << 30;
/// Free space margin on top of the bytes to download.
const SPACE_MARGIN: u64 = 512 << 20;

/// How an encrypted backup is unlocked.
pub enum Credential {
    Password(SecretString),
    /// The recovery key file (or just the `AGE-SECRET-KEY-1…` line).
    RecoveryKey(SecretString),
}

/// Backup opened and unlocked, ready for the restore.
pub struct Source {
    layout: Layout,
    identity: Option<age::x25519::Identity>,
    library_id: String,
    head: Marker,
    index: Vec<IndexEntry>,
}

/// What the backup contains, for the wizard.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub encrypted: bool,
    /// Date of the last run (Unix seconds).
    pub updated_at: i64,
    /// False if the last run did not copy everything.
    pub complete: bool,
    pub objects: u64,
    /// Bytes to download (on the destination).
    pub bytes: u64,
}

/// Restore phase, for the progress bar.
#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Catalog,
    Originals,
    Edits,
    Verify,
}

#[derive(Debug, Clone, Serialize)]
pub struct Progress {
    pub phase: Phase,
    pub done: u64,
    pub total: u64,
    pub bytes: u64,
}

/// Restore report.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub originals: u64,
    pub edits: u64,
    pub bytes: u64,
    /// Originals referenced by the catalog that the backup lacks (incomplete
    /// backup).
    pub missing: u64,
    /// Files that could not be downloaded or that failed verification (hash
    /// of the original or name on the destination).
    pub failed: Vec<String>,
    /// Working copies skipped: name invalid in the index or not accepted by
    /// this system (backup made on another operating system).
    pub skipped: u64,
    /// True if the user cancelled: it can be resumed.
    pub cancelled: bool,
}

/// Work in progress in the folder: only the same library is resumed.
#[derive(Serialize, Deserialize, PartialEq, Clone)]
struct WorkMarker {
    library_id: String,
    seq: u64,
    /// Catalog and working copies still to be updated to this manifest
    /// (resume after more runs of the backup, not finished yet): stays true
    /// even if the restore is interrupted again.
    #[serde(default)]
    refresh: bool,
}

/// The key from the recovery file (or the key alone).
fn recovery_token(text: &str) -> Option<&str> {
    text.split_whitespace()
        .find(|w| w.starts_with("AGE-SECRET-KEY-1"))
}

/// Opens the backup: description, key (with the password or the recovery
/// key, if encrypted), manifest and index, all checked. `pinned`: the public
/// key pinned locally for a configured destination.
pub fn open(
    remote: &dyn Remote,
    cred: Option<&Credential>,
    pinned: Option<&str>,
) -> Result<Source> {
    remote.probe()?;
    let Some((library_id, recipient)) = layout::describe(remote)? else {
        return Err(BackupError::Missing.into());
    };
    // The description is not authenticated: whoever can write to the
    // destination can remove the key and pass off a backup of their own as
    // genuine. A configured destination must declare the pinned key; with a
    // password or a recovery key an encrypted backup is expected.
    if let Some(p) = pinned {
        match recipient.as_deref() {
            Some(r) if r == p => {}
            Some(_) => return Err(BackupError::KeyChanged.into()),
            None => return Err(BackupError::NotEncrypted.into()),
        }
    }
    if recipient.is_none() && cred.is_some() {
        return Err(BackupError::NotEncrypted.into());
    }
    let identity = match recipient.as_deref() {
        None => None,
        Some(r) => {
            let id = match cred {
                Some(Credential::Password(pw)) => {
                    crypto::unlock_identity(&layout::read_identity(remote)?, pw)
                        .map_err(|_| BackupError::WrongPassword)?
                }
                Some(Credential::RecoveryKey(k)) => recovery_token(k.expose_secret())
                    .and_then(|t| crypto::parse_recovery_key(t).ok())
                    .ok_or(BackupError::WrongPassword)?,
                None => return Err(BackupError::WrongPassword.into()),
            };
            // A recovery key of another backup does not open this one.
            if !crypto::identity_matches(&id, r) {
                return Err(BackupError::WrongPassword.into());
            }
            Some(id)
        }
    };
    let layout = Layout::Repository(identity.as_ref().map(Keys::from_identity));
    let head = layout.read_head(remote)?.ok_or(BackupError::Missing)?;
    let (Some(name), Some(hash)) = (head.index.as_deref(), head.index_hash.as_deref()) else {
        // Created but never reached the end of a run: nothing to restore.
        return Err(BackupError::Missing.into());
    };
    if head.catalog.is_none() || head.catalog_hash.is_none() {
        return Err(BackupError::Missing.into());
    }
    let f = download(
        remote,
        name,
        hash,
        INDEX_MAX,
        tempfile::tempfile()?,
        &AtomicBool::new(false),
    )?;
    let mut raw = Vec::new();
    plain(f, identity.as_ref(), true)?
        .take(INDEX_MAX + 1)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > INDEX_MAX {
        return Err(BackupError::BadMarker.into());
    }
    let index: Index = serde_json::from_slice(&raw).map_err(|_| BackupError::BadMarker)?;
    Ok(Source {
        layout,
        identity,
        library_id,
        head,
        index: index.objects,
    })
}

impl Source {
    pub fn library_id(&self) -> &str {
        &self.library_id
    }

    pub fn summary(&self) -> Summary {
        let (objects, bytes) = self
            .index
            .iter()
            .filter(|e| e.missing_since.is_none())
            .fold((0u64, 0u64), |(n, b), e| {
                (n.saturating_add(1), b.saturating_add(e.size))
            });
        Summary {
            encrypted: self.identity.is_some(),
            updated_at: self.head.updated_at,
            complete: self.head.complete,
            objects,
            bytes,
        }
    }
}

/// Writer that computes BLAKE3 and counts bytes, and stops on cancellation
/// or beyond `cap` bytes.
struct Hashing<'a, W: Write> {
    inner: W,
    hasher: blake3::Hasher,
    n: u64,
    cap: u64,
    cancel: &'a AtomicBool,
}

impl<W: Write> Write for Hashing<'_, W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("restore cancelled"));
        }
        if self.n.saturating_add(b.len() as u64) > self.cap {
            return Err(std::io::Error::other("file larger than expected"));
        }
        let k = self.inner.write(b)?;
        self.hasher.update(&b[..k]);
        self.n += k as u64;
        Ok(k)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Downloads `name` into `file`, at most `cap` bytes, checks the BLAKE3 of
/// the received bytes (from the manifest or the index) and returns the file
/// rewound. With the size from the index, `cap` is that size.
fn download(
    remote: &dyn Remote,
    name: &str,
    hash: &str,
    cap: u64,
    mut file: File,
    cancel: &AtomicBool,
) -> Result<File> {
    check_rel(name)?;
    let h = {
        let mut w = Hashing {
            inner: BufWriter::new(&mut file),
            hasher: blake3::Hasher::new(),
            n: 0,
            cap,
            cancel,
        };
        remote.get(name, &mut w)?;
        w.flush()?;
        w.hasher.finalize().to_hex().to_string()
    };
    if h != hash {
        bail!("{}: {name}", photocore::tr!(BackupVerifyFailed));
    }
    file.rewind()?;
    Ok(file)
}

/// Plaintext bytes of a downloaded and already checked file.
fn plain<'a>(
    f: File,
    id: Option<&'a age::x25519::Identity>,
    zstd: bool,
) -> Result<Box<dyn Read + 'a>> {
    let r: Box<dyn Read + 'a> = Box::new(BufReader::new(f));
    let r = match id {
        Some(id) => crypto::decrypt(r, id)?,
        None => r,
    };
    Ok(if zstd {
        Box::new(zstd::stream::read::Decoder::new(r)?)
    } else {
        r
    })
}

/// Copies `src` into `dest` through a temporary file next to it, with fsync:
/// a final file is either complete or absent. More than `cap` bytes is an
/// error.
fn write_atomic(dest: &Path, src: &mut dyn Read, cap: u64) -> Result<u64> {
    let dir = dest.parent().context("restore path")?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp",
        dest.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    let res = (|| -> Result<u64> {
        let mut f = File::create(&tmp)?;
        let n = {
            let mut w = BufWriter::new(&mut f);
            let n = std::io::copy(&mut src.take(cap.saturating_add(1)), &mut w)?;
            w.flush()?;
            n
        };
        if n > cap {
            bail!(photocore::tr!(InvalidBackup));
        }
        f.sync_all()?;
        Ok(n)
    })();
    match res {
        Ok(n) => {
            fs::rename(&tmp, dest)?;
            Ok(n)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Files that operating systems put in a folder on their own: they do not
/// make it "not empty".
fn is_system_file(name: &str) -> bool {
    name.starts_with('.')
        || name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case("Thumbs.db")
}

/// What to do in the chosen folder.
#[derive(Debug, PartialEq)]
enum Resume {
    /// Empty folder, or resume of the same manifest.
    Same,
    /// Resume of the same library, but the backup has done more runs: the
    /// catalog and working copies are downloaded again.
    Newer,
}

/// The chosen folder is fine: empty (apart from system files), or holding an
/// interrupted restore of the same library.
fn prepare_target(target: &Path, marker: &WorkMarker) -> Result<Resume> {
    fs::create_dir_all(target)?;
    let work = target.join(WORK_DIR);
    let current = fs::read(work.join(WORK_MARKER))
        .ok()
        .and_then(|b| serde_json::from_slice::<WorkMarker>(&b).ok());
    let resume = match current {
        Some(c) if c.library_id == marker.library_id && c.seq == marker.seq => {
            return Ok(if c.refresh {
                Resume::Newer
            } else {
                Resume::Same
            });
        }
        Some(c) if c.library_id == marker.library_id => Resume::Newer,
        _ => {
            // Never write inside a library or a folder with other files
            // (including an interrupted restore of another library).
            for e in fs::read_dir(target)? {
                let name = e?.file_name();
                let name = name.to_string_lossy();
                if !is_system_file(&name) || name == WORK_DIR {
                    return Err(BackupError::NotEmpty.into());
                }
            }
            Resume::Same
        }
    };
    fs::create_dir_all(&work)?;
    let m = WorkMarker {
        refresh: resume == Resume::Newer,
        ..marker.clone()
    };
    write_marker(&work, &m)?;
    Ok(resume)
}

fn write_marker(work: &Path, m: &WorkMarker) -> Result<()> {
    write_atomic(
        &work.join(WORK_MARKER),
        &mut serde_json::to_vec(m)?.as_slice(),
        1 << 20,
    )?;
    Ok(())
}

/// Catalog objects that run code: triggers, views and virtual tables (the
/// only tables without a root page), as (type, name, sql). They are
/// recognized by structure, not by SQL text.
fn schema_objects(c: &rusqlite::Connection) -> Result<Vec<(String, String, Option<String>)>> {
    let mut st = c.prepare(
        "SELECT type, name, sql FROM sqlite_master
         WHERE type IN ('trigger', 'view') OR (type = 'table' AND rootpage = 0)
         ORDER BY type, name",
    )?;
    let v = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// Checks the downloaded catalog before opening it as a library: intact, of
/// a version the app knows and, if the backup is not encrypted (hence not
/// authenticated), without triggers, views or virtual tables other than
/// those the app itself creates.
fn check_catalog(path: &Path, scratch: &Path, authenticated: bool) -> Result<()> {
    let bad = || anyhow::anyhow!(photocore::tr!(InvalidBackup));
    let c = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.execute_batch("PRAGMA trusted_schema = OFF;")?;
    let ok: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|_| bad())?;
    if ok != "ok" {
        return Err(bad());
    }
    // Version read on this connection (with trusted_schema off), not with the
    // normal opening of the library.
    let version: Option<i64> = c
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .map_err(|_| bad())?;
    match version {
        Some(v) if v > photocore::db::SCHEMA_VERSION => return Err(BackupError::TooNew.into()),
        Some(_) => {}
        None => return Err(bad()),
    }
    if authenticated {
        return Ok(());
    }
    // Reference schema: a new catalog created by the app.
    let fresh = scratch.join("schema.db");
    let clean = || {
        for f in ["schema.db", "schema.db-wal", "schema.db-shm"] {
            let _ = fs::remove_file(scratch.join(f));
        }
    };
    clean();
    drop(photocore::db::Db::open(&fresh)?);
    let known = schema_objects(&rusqlite::Connection::open(&fresh)?);
    clean();
    let known = known?;
    if schema_objects(&c)?.iter().any(|o| !known.contains(o)) {
        log::warn!("restore: catalog with unknown schema objects");
        return Err(bad());
    }
    Ok(())
}

/// Originals referenced by the catalog: hash, codec and size.
fn catalog_blobs(path: &Path) -> Result<Vec<(String, Codec, u64)>> {
    let c =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    c.execute_batch("PRAGMA trusted_schema = OFF;")?;
    let mut st = c.prepare("SELECT hash, codec, stored_size FROM blobs")?;
    let rows = st
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (hash, codec, size) in rows {
        // Hex-only names: they become paths on the disk.
        if !is_valid_hash(&hash) {
            bail!(photocore::tr!(InvalidBackup));
        }
        let size =
            u64::try_from(size).map_err(|_| anyhow::anyhow!(photocore::tr!(InvalidBackup)))?;
        out.push((hash, Codec::parse(&codec)?, size));
    }
    Ok(out)
}

/// Path in the library of a working copy (`edits/…`), checked.
fn edit_path(target: &Path, rel: &str) -> Option<PathBuf> {
    if !rel.starts_with("edits/") || check_rel(rel).is_err() {
        return None;
    }
    Some(
        rel.split('/')
            .fold(target.to_path_buf(), |p, part| p.join(part)),
    )
}

/// Outcome of a file: error of the destination (the restore stops and is
/// resumed) or of this file only.
enum Step {
    Done(u64),
    Cancelled,
    Failed,
}

fn step(
    remote: &dyn Remote,
    target: &Path,
    res: Result<u64>,
    cancel: &AtomicBool,
    what: &str,
) -> Result<Step> {
    match res {
        Ok(n) => Ok(Step::Done(n)),
        Err(_) if cancel.load(Ordering::SeqCst) => Ok(Step::Cancelled),
        Err(e) if crate::engine::is_unreachable(&e) => Err(e),
        // Destination gone or disk full: all the following files would fail
        // one by one. Stop and resume later.
        Err(e) if remote.probe().is_err() => {
            log::warn!("restore: destination not reachable ({what}): {e:#}");
            Err(BackupError::Unreachable.into())
        }
        Err(_) if photocore::store::free_space(target).is_some_and(|f| f < SPACE_MARGIN / 4) => {
            Err(BackupError::NoSpace.into())
        }
        Err(e) => {
            log::warn!("restore: {what}: {e:#}");
            Ok(Step::Failed)
        }
    }
}

/// Restores the backup into `target` (new, empty folder, or one holding an
/// interrupted restore of the same backup). At the end `target` is a library
/// that can be opened, with the same identifier as the source library: the
/// backup can continue from there.
pub fn restore(
    remote: &dyn Remote,
    src: &Source,
    target: &Path,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&Progress),
) -> Result<Report> {
    let cancelled = || cancel.load(Ordering::SeqCst);
    let mut rep = Report::default();
    let resume = prepare_target(
        target,
        &WorkMarker {
            library_id: src.library_id.clone(),
            seq: src.head.seq,
            refresh: false,
        },
    )?;
    let work = target.join(WORK_DIR);
    let id = src.identity.as_ref();

    // 1. Catalog (from the manifest), checked before everything else. On a
    // resume after more runs of the backup it is replaced with the new one.
    on(&Progress {
        phase: Phase::Catalog,
        done: 0,
        total: 1,
        bytes: 0,
    });
    let db = target.join("library.db");
    if resume == Resume::Newer || !db.exists() {
        let name = src.head.catalog.as_deref().context("catalog")?;
        let hash = src.head.catalog_hash.as_deref().context("catalog")?;
        let staged = work.join("library.db");
        let res = (|| -> Result<()> {
            let f = download(
                remote,
                name,
                hash,
                CATALOG_MAX,
                tempfile::tempfile_in(&work)?,
                cancel,
            )?;
            write_atomic(&staged, &mut plain(f, id, true)?, CATALOG_MAX)?;
            check_catalog(&staged, &work, id.is_some())?;
            fs::rename(&staged, &db)?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&staged);
            if cancelled() {
                rep.cancelled = true;
                return Ok(rep);
            }
            return Err(e);
        }
    }
    let blobs = catalog_blobs(&db)?;
    let store_root = target.join("originals");
    let path_of = |hash: &str| store_root.join(&hash[..2]).join(hash);
    let present =
        |hash: &str, size: u64| fs::metadata(path_of(hash)).is_ok_and(|m| m.len() == size);

    // 2. Working copies from the index (names and paths checked).
    let mut edits: Vec<(&IndexEntry, PathBuf)> = Vec::new();
    for e in src.index.iter().filter(|e| e.missing_since.is_none()) {
        let Some(rel) = e.plain.as_deref().filter(|p| !is_valid_hash(p)) else {
            continue;
        };
        match edit_path(target, rel) {
            Some(p) if e.name == src.layout.edit_name(rel) => edits.push((e, p)),
            _ => {
                log::warn!("restore: working copy with an invalid name");
                rep.skipped += 1;
            }
        }
    }

    // Space: what is still left to download, plus a margin.
    let needed = blobs
        .iter()
        .filter(|(h, _, size)| !present(h, *size))
        .map(|(_, _, size)| *size)
        .chain(edits.iter().map(|(e, _)| e.size))
        .fold(SPACE_MARGIN, u64::saturating_add);
    if photocore::store::free_space(target).is_some_and(|free| free < needed) {
        return Err(BackupError::NoSpace.into());
    }

    // 3. Originals: from the index, by plaintext hash.
    let by_plain: HashMap<&str, &IndexEntry> = src
        .index
        .iter()
        .filter_map(|e| e.plain.as_deref().map(|p| (p, e)))
        .collect();
    let total = blobs.len() as u64;
    for (i, (hash, _, size)) in blobs.iter().enumerate() {
        if cancelled() {
            rep.cancelled = true;
            return Ok(rep);
        }
        on(&Progress {
            phase: Phase::Originals,
            done: i as u64,
            total,
            bytes: rep.bytes,
        });
        if present(hash, *size) {
            rep.originals += 1;
            continue;
        }
        let Some(e) = by_plain.get(hash.as_str()) else {
            rep.missing += 1;
            continue;
        };
        // The name must be the one the key gives to this original: an index
        // cannot make another file be written in its place.
        if e.name != src.layout.blob_name(hash) {
            rep.failed.push(hash.clone());
            continue;
        }
        let dest = path_of(hash);
        let res = (|| -> Result<u64> {
            let f = download(
                remote,
                &e.name,
                &e.hash,
                e.size,
                tempfile::tempfile_in(&work)?,
                cancel,
            )?;
            let n = write_atomic(&dest, &mut plain(f, id, false)?, *size)?;
            if n != *size {
                let _ = fs::remove_file(&dest);
                bail!("{}: {hash}", photocore::tr!(BackupVerifyFailed));
            }
            Ok(e.size)
        })();
        match step(remote, target, res, cancel, hash)? {
            Step::Done(n) => {
                rep.originals += 1;
                rep.bytes = rep.bytes.saturating_add(n);
            }
            Step::Cancelled => {
                rep.cancelled = true;
                return Ok(rep);
            }
            Step::Failed => rep.failed.push(hash.clone()),
        }
    }

    // 4. Working copies of external editors. On a resume after more runs
    // they are all downloaded again: they may have changed.
    let total = edits.len() as u64;
    let mut edits_failed = false;
    for (i, (e, dest)) in edits.iter().enumerate() {
        if cancelled() {
            rep.cancelled = true;
            return Ok(rep);
        }
        on(&Progress {
            phase: Phase::Edits,
            done: i as u64,
            total,
            bytes: rep.bytes,
        });
        if resume == Resume::Same && dest.exists() {
            rep.edits += 1;
            continue;
        }
        let res = (|| -> Result<u64> {
            let f = download(
                remote,
                &e.name,
                &e.hash,
                e.size,
                tempfile::tempfile_in(&work)?,
                cancel,
            )?;
            // A plaintext file is not larger than the encrypted one.
            write_atomic(dest, &mut plain(f, id, false)?, e.size)?;
            Ok(e.size)
        })();
        // Name this system does not accept (backup made elsewhere): it stays
        // so at every resume, skip it like invalid names.
        let rel = e.plain.as_deref().unwrap_or_default();
        let res = match res {
            Err(err)
                if !crate::engine::portable_name(rel) && crate::engine::is_name_refused(&err) =>
            {
                log::warn!(
                    "restore: working copy with a name this system does not accept: {err:#}"
                );
                rep.skipped += 1;
                continue;
            }
            r => r,
        };
        match step(remote, target, res, cancel, &e.name)? {
            Step::Done(n) => {
                rep.edits += 1;
                rep.bytes = rep.bytes.saturating_add(n);
            }
            Step::Cancelled => {
                rep.cancelled = true;
                return Ok(rep);
            }
            Step::Failed => {
                rep.failed.push(e.name.clone());
                edits_failed = true;
            }
        }
    }

    // Catalog and working copies updated: a resume does not download them
    // again (a working copy not downloaded may be the old one).
    if resume == Resume::Newer && !edits_failed {
        write_marker(
            &work,
            &WorkMarker {
                library_id: src.library_id.clone(),
                seq: src.head.seq,
                refresh: false,
            },
        )?;
    }

    // 5. Full verification: every original against its hash.
    let store = BlobStore::new(&store_root)?;
    let total = blobs.len() as u64;
    for (i, (hash, codec, _)) in blobs.iter().enumerate() {
        if cancelled() {
            rep.cancelled = true;
            return Ok(rep);
        }
        on(&Progress {
            phase: Phase::Verify,
            done: i as u64,
            total,
            bytes: rep.bytes,
        });
        let path = store.path_for(hash);
        if !path.exists() {
            continue;
        }
        let bad = match store.verify(hash, *codec) {
            Ok(true) => false,
            // Wrong bytes: downloaded again on the next attempt.
            Ok(false) => {
                let _ = fs::remove_file(&path);
                true
            }
            // Could not be read: the file stays, retry.
            Err(e) => {
                log::warn!("restore: verification failed ({hash}): {e:#}");
                true
            }
        };
        if bad {
            rep.originals = rep.originals.saturating_sub(1);
            if !rep.failed.contains(hash) {
                rep.failed.push(hash.clone());
            }
        }
    }
    if rep.failed.is_empty() {
        // Done: no marker, the folder is an ordinary library. If the working
        // folder cannot be removed the library is still complete.
        if let Err(e) = fs::remove_dir_all(&work) {
            log::warn!("restore: working folder not removed: {e:#}");
        }
        photocore::store::sync_dir(target);
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_key_is_found_in_the_saved_file() {
        let text = "PhotoApp – chiave\n\nDestinazione: x\n\nAGE-SECRET-KEY-1ABC\n";
        assert_eq!(recovery_token(text), Some("AGE-SECRET-KEY-1ABC"));
        assert_eq!(recovery_token("nessuna chiave"), None);
    }

    #[test]
    fn edit_paths_stay_inside_the_library() {
        let t = Path::new("/r");
        assert_eq!(
            edit_path(t, "edits/a/b.tif"),
            Some(t.join("edits").join("a").join("b.tif"))
        );
        for bad in [
            "edits/../x",
            "/edits/a",
            "originals/ab/c",
            "edits/a\\b",
            "edits/c:d",
            "edits//a",
        ] {
            assert_eq!(edit_path(t, bad), None, "{bad}");
        }
    }

    #[test]
    fn an_unauthenticated_catalog_with_a_foreign_trigger_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.db");
        drop(photocore::db::Db::open(&db).unwrap());
        check_catalog(&db, dir.path(), false).unwrap();
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch("CREATE TRIGGER t AFTER INSERT ON assets BEGIN DELETE FROM assets; END;")
            .unwrap();
        drop(c);
        assert!(check_catalog(&db, dir.path(), false).is_err());
        // An encrypted backup is authenticated by the manifest.
        check_catalog(&db, dir.path(), true).unwrap();
    }

    #[test]
    fn the_reference_schema_is_the_current_one() {
        // The reference schema for unauthenticated catalogs is that of a new
        // catalog: if the version changes, a catalog backed up by an earlier
        // version may have different triggers and would be refused. Update
        // this test after thinking it through.
        assert_eq!(photocore::db::SCHEMA_VERSION, 5);
    }

    #[test]
    fn a_catalog_with_a_virtual_table_written_in_lowercase_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.db");
        drop(photocore::db::Db::open(&db).unwrap());
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch("create   virtual table x using fts5(a);")
            .unwrap();
        drop(c);
        assert!(check_catalog(&db, dir.path(), false).is_err());
    }

    #[test]
    fn views_and_commented_virtual_tables_are_refused_and_negative_sizes_too() {
        for sql in [
            "create/**/virtual table x using fts5(a);",
            "CREATE VIEW v AS SELECT 1;",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("library.db");
            drop(photocore::db::Db::open(&db).unwrap());
            rusqlite::Connection::open(&db)
                .unwrap()
                .execute_batch(sql)
                .unwrap();
            assert!(check_catalog(&db, dir.path(), false).is_err(), "{sql}");
        }
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.db");
        drop(photocore::db::Db::open(&db).unwrap());
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "INSERT INTO blobs (hash, codec, orig_size, stored_size) VALUES (?1, 'raw', 1, -1)",
                ["ab".repeat(32)],
            )
            .unwrap();
        assert!(catalog_blobs(&db).is_err());
    }

    #[test]
    fn a_download_larger_than_expected_is_refused() {
        use crate::remote::fake::FakeRemote;
        let r = FakeRemote::default();
        r.put("x", &mut &[7u8; 100][..]).unwrap();
        let h = blake3::hash(&[7u8; 100]).to_hex().to_string();
        let no = AtomicBool::new(false);
        assert!(download(&r, "x", &h, 99, tempfile::tempfile().unwrap(), &no).is_err());
        assert!(download(&r, "x", &h, 100, tempfile::tempfile().unwrap(), &no).is_ok());
    }

    #[test]
    fn a_folder_with_only_system_files_counts_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("T");
        fs::create_dir_all(&t).unwrap();
        fs::write(t.join("desktop.ini"), b"x").unwrap();
        fs::write(t.join(".DS_Store"), b"x").unwrap();
        let m = WorkMarker {
            library_id: "lib".into(),
            seq: 3,
            refresh: false,
        };
        assert_eq!(prepare_target(&t, &m).unwrap(), Resume::Same);
        // Same library, newer manifest: resume.
        let newer = WorkMarker {
            library_id: "lib".into(),
            seq: 7,
            refresh: false,
        };
        assert_eq!(prepare_target(&t, &newer).unwrap(), Resume::Newer);
        // Interrupted before updating the catalog and working copies: the
        // resume still updates them.
        assert_eq!(prepare_target(&t, &newer).unwrap(), Resume::Newer);
        write_marker(&t.join(WORK_DIR), &newer).unwrap();
        assert_eq!(prepare_target(&t, &newer).unwrap(), Resume::Same);
        // Another library: no.

        let other = WorkMarker {
            library_id: "altra".into(),
            seq: 7,
            refresh: false,
        };
        fs::write(t.join("library.db"), b"x").unwrap();
        assert_eq!(
            crate::engine::error_code(&prepare_target(&t, &other).unwrap_err()),
            "not_empty"
        );
    }

    #[test]
    fn a_catalog_from_a_newer_app_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.db");
        drop(photocore::db::Db::open(&db).unwrap());
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
            [(photocore::db::SCHEMA_VERSION + 1).to_string()],
        )
        .unwrap();
        drop(c);
        let err = check_catalog(&db, dir.path(), true).unwrap_err();
        assert_eq!(crate::engine::error_code(&err), "too_new");
    }
}
