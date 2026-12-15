//! Backup destinations: a common interface ([`Remote`]) with relative paths
//! separated by `/`, and the local folder ([`FsRemote`]: external disk,
//! mounted NAS, cloud-synced folder). S3, FTP and SFTP come with the same
//! interface.

use anyhow::{bail, Context, Result};
use photocore::sync::MutexExt;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Bytes read and written at each step of a copy.
const CHUNK: usize = 1 << 20;

pub trait Remote: Send + Sync {
    /// Is the destination reachable (disk connected, server responding)?
    fn probe(&self) -> Result<()>;
    /// Size of the object, `None` if it does not exist.
    fn stat(&self, path: &str) -> Result<Option<u64>>;
    /// Writes all of `src` to `path` atomically: a reader sees either the old
    /// file or the complete new one, never a half-written one. Returns the
    /// bytes written and the BLAKE3 of what was sent.
    fn put(&self, path: &str, src: &mut dyn Read) -> Result<(u64, String)>;
    /// Like `put`, but full durability (down to the physical medium) may
    /// only come with the next [`Remote::barrier`]: for the many files of a
    /// run, which are recorded as copied only after the barrier.
    fn put_batched(&self, path: &str, src: &mut dyn Read) -> Result<(u64, String)> {
        self.put(path, src)
    }
    /// Makes all writes done with `put_batched` durable.
    fn barrier(&self) -> Result<()> {
        Ok(())
    }
    /// No files or folders (apart from hidden ones) in the root.
    fn is_empty(&self) -> Result<bool>;
    /// Reads the object back from the destination (not from a local cache,
    /// where possible) and returns its size and BLAKE3.
    fn read_back(&self, path: &str) -> Result<(u64, String)>;
    /// Is the object just written the one that was sent? By default it is
    /// read back in full; a service that checks the received bytes itself
    /// (S3 with `Content-MD5`) can answer without downloading it again.
    fn verify(&self, path: &str, size: u64, sent: &str) -> Result<bool> {
        let (n, h) = self.read_back(path)?;
        Ok(n == size && h == sent)
    }
    /// Downloads the object into `out`.
    fn get(&self, path: &str, out: &mut dyn Write) -> Result<u64>;
    /// Files directly inside `dir` ("" = root): name and size.
    /// A folder that does not exist is empty.
    fn list(&self, dir: &str) -> Result<Vec<(String, u64)>>;
    /// Deletes the object (no error if it is already gone).
    fn delete(&self, path: &str) -> Result<()>;
}

/// Checks a relative path on the destination: no absolute paths, `..`, `\`,
/// `:`, control characters. Every path comes from the program itself, but a
/// bug here must never be able to write outside the backup folder.
pub fn check_rel(path: &str) -> Result<()> {
    let ok = !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(|c| c.is_control())
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.contains(':'));
    if !ok {
        bail!("invalid path in the backup: {path:?}");
    }
    Ok(())
}

/// Copies `src` into `out`, computing the BLAKE3 of what goes through.
pub(crate) fn pump(src: &mut dyn Read, out: &mut dyn Write) -> Result<(u64, String)> {
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; CHUNK];
    let mut n = 0u64;
    loop {
        let k = src.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        out.write_all(&buf[..k])?;
        n += k as u64;
    }
    Ok((n, h.finalize().to_hex().to_string()))
}

/// Local folder: external disk, mounted network volume, OneDrive/Dropbox/
/// iCloud folder. `root` is the backup folder
/// (`<destination>/<Name>.photoapp`).
pub struct FsRemote {
    root: PathBuf,
    /// Folders with files written by `put_batched` since the last barrier.
    dirty: Mutex<HashSet<PathBuf>>,
    /// The backup folder existed (or was created) during this run: if it
    /// then vanishes, the disk was disconnected and it must not be recreated.
    root_seen: std::sync::atomic::AtomicBool,
}

/// Prefix of temporary files: it starts with ".tmp" so that whoever opens the
/// backup as a library recognizes them as leftovers and cleans them up, and
/// the run removes them from the blob folders (see `engine::check_destination`).
pub const TEMP_PREFIX: &str = ".tmp-copy-";

/// Prefix of the temporary files written up to 0.1.9: leftovers with it
/// are cleaned up too.
const LEGACY_TEMP_PREFIX: &str = ".tmp-copia-";

/// Is this a temporary file of ours (current or old name)?
pub fn is_temp_name(n: &str) -> bool {
    (n.starts_with(TEMP_PREFIX) || n.starts_with(LEGACY_TEMP_PREFIX)) && n.ends_with(".tmp")
}

/// Some file systems (FUSE, certain network shares) do not support syncing
/// and answer EINVAL or ENOTSUP: there we carry on, because the read-back
/// after the write checks the file anyway.
fn tolerate_unsupported(r: std::io::Result<()>) -> std::io::Result<()> {
    match r {
        #[cfg(unix)]
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::ENOTSUP)) => {
            log::debug!("sync not supported by the destination: {e}");
            Ok(())
        }
        r => r,
    }
}

/// Renames the temporary file into place. On Windows an antivirus or the sync
/// client may briefly keep the file to be replaced open ("access denied"):
/// retry a few times.
fn persist(mut tmp: tempfile::NamedTempFile, dest: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match tmp.persist(dest) {
            Ok(_) => return Ok(()),
            Err(e)
                if cfg!(windows)
                    && e.error.kind() == std::io::ErrorKind::PermissionDenied
                    && tries < 5 =>
            {
                tries += 1;
                tmp = e.file;
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(e) => return Err(e.error),
        }
    }
}

impl FsRemote {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            dirty: Mutex::new(HashSet::new()),
            root_seen: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The backup folder exists, or is created (not recursively) if its
    /// parent folder exists. If it existed and vanished mid-run (disk or NAS
    /// disconnected, empty mount point) it is not recreated: everything else
    /// would end up on the system disk.
    fn ensure_root(&self) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.root.is_dir() {
            self.root_seen.store(true, Ordering::Relaxed);
            return Ok(());
        }
        let parent_ok = self.root.parent().is_some_and(|p| p.is_dir());
        if self.root_seen.load(Ordering::Relaxed) || !parent_ok {
            log::warn!("{} vanished during the run", self.root.display());
            return Err(crate::engine::BackupError::Unreachable.into());
        }
        match fs::create_dir(&self.root) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        self.root_seen.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn write(&self, path: &str, src: &mut dyn Read, batched: bool) -> Result<(u64, String)> {
        let dest = self.path(path)?;
        let dir = dest.parent().context("folder")?;
        // Only under a backup folder that already exists: see `ensure_root`.
        self.ensure_root()?;
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .suffix(".tmp")
            .tempfile_in(dir)?;
        let res = pump(src, tmp.as_file_mut())?;
        if batched {
            // Down to the disk cache; the barrier flushes it (macOS).
            tolerate_unsupported(photocore::store::sync_file(tmp.as_file()))?;
        } else {
            tolerate_unsupported(photocore::store::full_sync(tmp.as_file()))?;
        }
        persist(tmp, &dest)?;
        if !batched {
            photocore::store::sync_dir(dir);
        } else {
            self.dirty.lock_ok().insert(dir.to_path_buf());
        }
        Ok(res)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, rel: &str) -> Result<PathBuf> {
        if rel.is_empty() {
            return Ok(self.root.clone());
        }
        check_rel(rel)?;
        Ok(self.root.join(rel))
    }
}

/// Opens a file to read it back from the disk and not from the system cache
/// (macOS: F_NOCACHE), so the check really verifies what is written.
/// Elsewhere data read right after the write may come from the cache: the
/// check still verifies that the complete file is in place.
fn open_uncached(path: &Path) -> std::io::Result<File> {
    let f = File::open(path)?;
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: descriptor valid for the whole lifetime of `f`.
        if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1) } == -1 {
            // Read back anyway, perhaps from the cache: log it.
            log::debug!(
                "read-back without F_NOCACHE: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(f)
}

impl Remote for FsRemote {
    fn probe(&self) -> Result<()> {
        // The folder containing the backup must exist: if the disk is not
        // connected nothing is created in its place (it would end up on the
        // system disk, in an empty mount point).
        let parent = self.root.parent().context("backup folder")?;
        if !parent.is_dir() {
            log::info!("{} not reachable", parent.display());
            return Err(crate::engine::BackupError::Unreachable.into());
        }
        Ok(())
    }

    fn stat(&self, path: &str) -> Result<Option<u64>> {
        match fs::metadata(self.path(path)?) {
            Ok(m) if m.is_file() => Ok(Some(m.len())),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn put(&self, path: &str, src: &mut dyn Read) -> Result<(u64, String)> {
        self.write(path, src, false)
    }

    fn put_batched(&self, path: &str, src: &mut dyn Read) -> Result<(u64, String)> {
        self.write(path, src, true)
    }

    fn barrier(&self) -> Result<()> {
        let dirs: Vec<PathBuf> = self.dirty.lock_ok().drain().collect();
        if dirs.is_empty() {
            return Ok(());
        }
        // The renames of the batch's files: one sync per folder instead of
        // one per file.
        for d in &dirs {
            photocore::store::sync_dir(d);
        }
        // On macOS a single F_FULLFSYNC then flushes the disk cache for all
        // the files and folders written before (like the store's
        // `durability_barrier`). Elsewhere the content of each file is
        // already durable (`sync_all`).
        #[cfg(target_os = "macos")]
        {
            let res = File::open(&dirs[0]).and_then(|d| photocore::store::full_sync(&d));
            if let Err(e) = tolerate_unsupported(res) {
                // The folders go back to needing a sync: nothing is recorded
                // as copied until the barrier succeeds.
                self.dirty.lock_ok().extend(dirs);
                return Err(e.into());
            }
        }
        #[cfg(not(target_os = "macos"))]
        drop(dirs);
        Ok(())
    }

    fn is_empty(&self) -> Result<bool> {
        let rd = match fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e.into()),
        };
        for e in rd {
            if !e?.file_name().to_string_lossy().starts_with('.') {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn read_back(&self, path: &str) -> Result<(u64, String)> {
        let f = open_uncached(&self.path(path)?)?;
        pump(
            &mut BufReader::with_capacity(CHUNK, f),
            &mut std::io::sink(),
        )
    }

    fn get(&self, path: &str, out: &mut dyn Write) -> Result<u64> {
        let f = File::open(self.path(path)?)?;
        Ok(pump(&mut BufReader::with_capacity(CHUNK, f), out)?.0)
    }

    fn list(&self, dir: &str) -> Result<Vec<(String, u64)>> {
        let rd = match fs::read_dir(self.path(dir)?) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        for e in rd {
            let e = e?;
            let md = e.metadata()?;
            if md.is_file() {
                if let Some(n) = e.file_name().to_str() {
                    out.push((n.to_string(), md.len()));
                }
            }
        }
        Ok(out)
    }

    fn delete(&self, path: &str) -> Result<()> {
        let p = self.path(path)?;
        if photocore::fsx::remove_file_if_exists(&p)? {
            if let Some(d) = p.parent() {
                photocore::store::sync_dir(d);
            }
        }
        Ok(())
    }
}

/// In-memory destination with on-demand faults, for the engine tests.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct FakeRemote {
        pub files: Mutex<BTreeMap<String, Vec<u8>>>,
        /// Destination not reachable.
        pub offline: AtomicBool,
        /// Number (from 1, counting all writes) of the write that stores a
        /// byte different from the one sent; 0 = none.
        pub corrupt_put_at: AtomicUsize,
        /// After how many successful writes the others fail (0 = never).
        pub fail_after_puts: AtomicUsize,
        /// Deletes fail (file locked or read-only).
        pub fail_deletes: AtomicBool,
        /// `list` fails while the destination is reachable.
        pub fail_list: AtomicBool,
        /// After how many writes the backup is opened as a library (the
        /// "detached" marker appears); 0 = never.
        pub detach_after_puts: AtomicUsize,
        pub puts: AtomicUsize,
        pub deletes: AtomicUsize,
        pub barriers: AtomicUsize,
    }

    impl FakeRemote {
        fn up(&self) -> Result<()> {
            if self.offline.load(Ordering::SeqCst) {
                return Err(crate::engine::BackupError::Unreachable.into());
            }
            Ok(())
        }
        pub fn has(&self, path: &str) -> bool {
            self.files.lock().unwrap().contains_key(path)
        }
        pub fn names(&self, prefix: &str) -> Vec<String> {
            self.files
                .lock()
                .unwrap()
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect()
        }
    }

    impl Remote for FakeRemote {
        fn probe(&self) -> Result<()> {
            self.up()
        }
        fn stat(&self, path: &str) -> Result<Option<u64>> {
            self.up()?;
            Ok(self.files.lock().unwrap().get(path).map(|v| v.len() as u64))
        }
        fn put(&self, path: &str, src: &mut dyn Read) -> Result<(u64, String)> {
            self.up()?;
            check_rel(path)?;
            let limit = self.fail_after_puts.load(Ordering::SeqCst);
            if limit > 0 && self.puts.load(Ordering::SeqCst) >= limit {
                bail!("write interrupted");
            }
            let mut data = Vec::new();
            let res = pump(src, &mut data)?;
            if self.corrupt_put_at.load(Ordering::SeqCst) == self.puts.load(Ordering::SeqCst) + 1 {
                if let Some(b) = data.first_mut() {
                    *b ^= 0xff;
                } else {
                    data.push(1);
                }
            }
            self.files.lock().unwrap().insert(path.to_string(), data);
            let n = self.puts.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.detach_after_puts.load(Ordering::SeqCst) {
                self.files.lock().unwrap().insert(
                    photocore::library::BACKUP_MARKER_DETACHED.to_string(),
                    b"{}".to_vec(),
                );
            }
            Ok(res)
        }
        fn barrier(&self) -> Result<()> {
            self.up()?;
            self.barriers.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn is_empty(&self) -> Result<bool> {
            self.up()?;
            Ok(self
                .files
                .lock()
                .unwrap()
                .keys()
                .all(|k| k.starts_with('.')))
        }
        fn read_back(&self, path: &str) -> Result<(u64, String)> {
            self.up()?;
            let files = self.files.lock().unwrap();
            let d = files.get(path).context("not found")?;
            Ok((d.len() as u64, blake3::hash(d).to_hex().to_string()))
        }
        fn get(&self, path: &str, out: &mut dyn Write) -> Result<u64> {
            self.up()?;
            let files = self.files.lock().unwrap();
            let d = files.get(path).context("not found")?;
            out.write_all(d)?;
            Ok(d.len() as u64)
        }
        fn list(&self, dir: &str) -> Result<Vec<(String, u64)>> {
            self.up()?;
            if self.fail_list.load(Ordering::SeqCst) {
                anyhow::bail!("listing failed");
            }
            let prefix = if dir.is_empty() {
                String::new()
            } else {
                format!("{dir}/")
            };
            Ok(self
                .files
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(k, v)| {
                    let rest = k.strip_prefix(&prefix)?;
                    (!rest.contains('/')).then(|| (rest.to_string(), v.len() as u64))
                })
                .collect())
        }
        fn delete(&self, path: &str) -> Result<()> {
            self.up()?;
            if self.fail_deletes.load(Ordering::SeqCst) {
                anyhow::bail!("access denied");
            }
            self.files.lock().unwrap().remove(path);
            self.deletes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn temp_names_current_and_legacy() {
        assert!(is_temp_name(".tmp-copy-abc.tmp"));
        assert!(is_temp_name(".tmp-copia-abc.tmp"));
        // Only our temporary files: never a blob or another name.
        assert!(!is_temp_name(".tmp-copia-abc"));
        assert!(!is_temp_name("0123abcd"));
        assert!(!is_temp_name("x.tmp-copy-a.tmp"));
    }
    use super::*;

    #[test]
    fn relative_paths_never_leave_the_copy() {
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a//b",
            "a/./b",
            "c:\\x",
            "a\\b",
            "a\0b",
            "C:/x",
        ] {
            assert!(check_rel(bad).is_err(), "{bad:?}");
        }
        for good in ["library.db", "originals/ab/abcdef", "edits/12/IMG 1.xmp"] {
            check_rel(good).unwrap();
        }
    }

    #[test]
    fn fs_put_is_atomic_and_read_back_matches() {
        let dir = tempfile::tempdir().unwrap();
        let r = FsRemote::new(dir.path().join("L.photoapp"));
        r.probe().unwrap();
        assert!(r.is_empty().unwrap());
        let (n, h) = r.put("originals/ab/x", &mut &b"data"[..]).unwrap();
        assert_eq!(n, 4);
        assert!(!r.is_empty().unwrap());
        r.put_batched("originals/cd/y", &mut &b"data"[..]).unwrap();
        r.barrier().unwrap();
        assert_eq!(r.stat("originals/cd/y").unwrap(), Some(4));
        assert_eq!(r.read_back("originals/ab/x").unwrap(), (4, h));
        assert_eq!(r.stat("originals/ab/x").unwrap(), Some(4));
        assert_eq!(r.list("originals/ab").unwrap(), vec![("x".to_string(), 4)]);
        // No temporary file left behind.
        assert_eq!(
            fs::read_dir(dir.path().join("L.photoapp/originals/ab"))
                .unwrap()
                .count(),
            1
        );
        r.delete("originals/ab/x").unwrap();
        r.delete("originals/ab/x").unwrap();
        assert_eq!(r.stat("originals/ab/x").unwrap(), None);
    }

    #[test]
    fn fs_probe_fails_when_the_disk_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let r = FsRemote::new(dir.path().join("Disk/L.photoapp"));
        assert!(r.probe().is_err());
    }

    #[test]
    fn fs_copy_folder_not_recreated_if_it_vanishes_mid_run() {
        // Disk disconnected mid-run: the empty mount point remains.
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("nas");
        fs::create_dir_all(&mount).unwrap();
        let r = FsRemote::new(mount.join("L.photoapp"));
        r.put("originals/ab/x", &mut &b"data"[..]).unwrap();
        fs::remove_dir_all(mount.join("L.photoapp")).unwrap();
        let err = r.put("originals/cd/y", &mut &b"data"[..]).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<crate::engine::BackupError>(),
            Some(crate::engine::BackupError::Unreachable)
        ));
        assert!(!mount.join("L.photoapp").exists());
    }

    #[test]
    fn fs_copy_folder_created_only_inside_an_existing_folder() {
        let dir = tempfile::tempdir().unwrap();
        // Its parent folder does not exist (disk not connected): nothing.
        let r = FsRemote::new(dir.path().join("Disk/L.photoapp"));
        assert!(r.put_batched("library.db", &mut &b"x"[..]).is_err());
        assert!(!dir.path().join("Disk").exists());
        // It exists: the backup folder is created with the first file.

        let r = FsRemote::new(dir.path().join("L.photoapp"));
        r.put_batched("originals/ab/x", &mut &b"x"[..]).unwrap();
        assert!(dir.path().join("L.photoapp/originals/ab/x").exists());
    }
}
