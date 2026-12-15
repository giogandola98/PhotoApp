//! Minimal logger: the engine's `log::warn!` messages (unreadable files,
//! caches not regenerated…) go to stderr and, once the folder is set, also to
//! a self-rotating file (`app.log`, `app.1.log`, `app.2.log`, 1 MB each), so
//! they survive even when the app is not started from a terminal.
//! No extra dependencies.

use crate::sync::MutexExt;
use log::{Level, LevelFilter, Log, Metadata, Record};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Size beyond which the log file rotates.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// Files kept in total (the current one plus the previous ones).
pub const LOG_FILES: usize = 3;

/// After a failed rotation, how long before it is retried (writing goes on
/// to the current file).
const ROTATE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60);

/// Log file that rotates by size.
pub struct RotatingFile {
    dir: PathBuf,
    max: u64,
    keep: usize,
    file: Option<File>,
    size: u64,
    /// Next rotation attempt after a failed one.
    retry_rotate_at: Option<std::time::Instant>,
    /// The failed-rotation warning has already been given (only once).
    rotate_warned: bool,
}

/// Folder readable only by the user (0700 on Unix, even if it already existed
/// with other permissions): logs contain paths and file names.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Only a real folder: a link in its place is not followed.
        let md = std::fs::symlink_metadata(dir)?;
        if !md.is_dir() {
            return Err(std::io::Error::other(format!(
                "{}: not a folder",
                dir.display()
            )));
        }
        // On FAT/exFAT and some network shares permissions cannot be
        // changed: the log is written anyway, it is better than nothing.
        if md.permissions().mode() & 0o777 != 0o700 {
            if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
                eprintln!("{}: permissions not changed: {e}", dir.display());
            }
        }
    }
    Ok(())
}

/// Options to open a log file: readable only by the user on creation and, on
/// Unix, never through a symbolic link (a link put in place of the log would
/// make it write elsewhere).
/// On Windows links require privileges the user usually does not have: files
/// are opened normally.
fn log_open_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts
}

/// Makes a file readable only by the user (0600 on Unix), even if it already
/// existed with other permissions (e.g. logs written by 0.1.4).
pub fn make_private(f: &File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = f;
    Ok(())
}

/// Writes a log file (from scratch) readable only by the user.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = log_open_options()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    // Permissions not changeable (FAT/exFAT, some shares): write anyway.
    if let Err(e) = make_private(&f) {
        eprintln!("{}: permissions not changed: {e}", path.display());
    }
    f.write_all(data)?;
    f.flush()
}

/// Keeps only the newest `keep` files of `dir` whose name starts with
/// `prefix` (names embed a sortable timestamp, so "newest" is the name
/// order). A file that cannot be removed is logged and left in place.
pub fn prune_prefix(dir: &Path, prefix: &str, keep: usize) -> std::io::Result<()> {
    let mut logs: Vec<_> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(prefix))
        })
        .collect();
    logs.sort();
    let excess = logs.len().saturating_sub(keep);
    for old in &logs[..excess] {
        if let Err(e) = crate::fsx::remove_file_if_exists(old) {
            log::warn!("old log {} not removed: {e}", old.display());
        }
    }
    Ok(())
}

impl RotatingFile {
    pub fn new(dir: &Path, max: u64, keep: usize) -> std::io::Result<Self> {
        create_private_dir(dir)?;
        let mut r = Self {
            dir: dir.to_path_buf(),
            max,
            keep: keep.max(1),
            file: None,
            size: 0,
            retry_rotate_at: None,
            rotate_warned: false,
        };
        r.open()?;
        Ok(r)
    }

    /// `app.log` (index 0), `app.1.log`, `app.2.log`…
    pub fn path(&self, index: usize) -> PathBuf {
        if index == 0 {
            self.dir.join("app.log")
        } else {
            self.dir.join(format!("app.{index}.log"))
        }
    }

    fn open(&mut self) -> std::io::Result<()> {
        // The log may contain paths and file names: readable only by the
        // user, never through a link.
        let mut f = log_open_options()
            .create(true)
            .append(true)
            .open(self.path(0))?;
        // The mode applies only to a new file: an existing one is fixed.
        if let Err(e) = make_private(&f) {
            let _ = writeln!(std::io::stderr(), "log permissions not fixed: {e}");
        }
        // Unknown size: take the end position; if even that cannot be read,
        // the file is considered full (rotation stays active).
        self.size = f
            .metadata()
            .map(|m| m.len())
            .or_else(|_| std::io::Seek::seek(&mut f, std::io::SeekFrom::End(0)))
            .unwrap_or(self.max);
        self.file = Some(f);
        Ok(())
    }

    /// Shifts every file by one slot (the oldest is lost) and starts over.
    /// First `app.log` is renamed to a temporary name: if that is not possible
    /// (e.g. open in another program on Windows) nothing is touched, and the
    /// older logs are not lost at every attempt. Then the oldest is removed
    /// and the others shift down; on the first error it stops (a file not
    /// moved is never overwritten) and the temporary goes back to `app.log`.
    /// A temporary left over by an interrupted rotation takes the place of
    /// `app.1.log` on the next round. The error goes back to the caller,
    /// after reopening the current file anyway.
    fn rotate(&mut self) -> std::io::Result<()> {
        // On Windows an open file cannot be renamed: close it first.
        self.file = None;
        let res = self.shift();
        self.open()?;
        res
    }

    /// Temporary name of `app.log` during rotation.
    fn rotating_path(&self) -> PathBuf {
        self.dir.join("app.log.rotating")
    }

    fn shift(&self) -> std::io::Result<()> {
        let missing_ok = |r: std::io::Result<()>| match r {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        let remove_ok = |p: PathBuf| crate::fsx::remove_file_if_exists(&p).map(|_| ());
        let tmp = self.rotating_path();
        // Only one file in total: start over from scratch.
        if self.keep == 1 {
            return remove_ok(self.path(0));
        }
        let leftover = std::fs::symlink_metadata(&tmp).is_ok();
        if !leftover {
            match std::fs::rename(self.path(0), &tmp) {
                Ok(()) => {}
                // Nothing to rotate.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        // On the first error the temporary goes back in place (unless
        // `app.log` was recreated meanwhile: then it stays for the next round).
        let undo = |e: std::io::Error| {
            if !leftover {
                let _ = std::fs::rename(&tmp, self.path(0));
            }
            Err(e)
        };
        if let Err(e) = remove_ok(self.path(self.keep - 1)) {
            return undo(e);
        }
        for i in (1..self.keep - 1).rev() {
            if let Err(e) = missing_ok(std::fs::rename(self.path(i), self.path(i + 1))) {
                return undo(e);
            }
        }
        if let Err(e) = std::fs::rename(&tmp, self.path(1)) {
            return undo(e);
        }
        Ok(())
    }

    /// Writes a line with a single `write_all` (line and newline together: with
    /// several processes or threads lines do not interleave). If rotation
    /// failed, or the file had not opened, it tries to open it again.
    pub fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        let due = self
            .retry_rotate_at
            .is_none_or(|t| std::time::Instant::now() >= t);
        if self.size + line.len() as u64 + 1 > self.max && self.size > 0 && due {
            // Rotation failed (e.g. file open in another program on
            // Windows): keep going on the current file, reopened below, and
            // retry later. The warning is given only once.
            match self.rotate() {
                Ok(()) => self.retry_rotate_at = None,
                Err(e) => {
                    self.retry_rotate_at = Some(std::time::Instant::now() + ROTATE_BACKOFF);
                    if !self.rotate_warned {
                        self.rotate_warned = true;
                        let _ = writeln!(std::io::stderr(), "log rotation failed: {e}");
                    }
                }
            }
        }
        if self.file.is_none() {
            self.open()?;
        }
        if let Some(f) = self.file.as_mut() {
            let mut buf = String::with_capacity(line.len() + 1);
            buf.push_str(line);
            buf.push('\n');
            f.write_all(buf.as_bytes())?;
            self.size += buf.len() as u64;
        }
        Ok(())
    }
}

static FILE: Mutex<Option<RotatingFile>> = Mutex::new(None);

struct Logger;

impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool {
        // From the engine also info messages; from libraries only warnings.
        let ours = m.target().starts_with("photocore") || m.target().starts_with("photoapp");
        m.level() <= Level::Warn || (ours && m.level() <= Level::Info)
    }

    fn log(&self, r: &Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let line = format!(
            "[{} {}] {}",
            r.level(),
            r.target(),
            escape_controls(&r.args().to_string())
        );
        // `writeln!` and not `eprintln!`: a closed stderr is not a panic.
        let _ = writeln!(std::io::stderr(), "{line}");
        let mut g = FILE.lock_ok();
        if let Some(f) = g.as_mut() {
            let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = f.write_line(&format!("{stamp} {line}"));
        }
    }

    fn flush(&self) {
        if let Some(f) = FILE.lock_ok().as_mut().and_then(|r| r.file.as_mut()) {
            let _ = f.flush();
        }
    }
}

/// Unicode line separators that `char::is_control` does not cover (U+0085 it
/// does, but it is listed for clarity).
fn is_line_separator(c: char) -> bool {
    matches!(c, '\u{2028}' | '\u{2029}' | '\u{85}')
}

/// Invisible characters that change how text looks: direction controls
/// (U+202A…U+202E, U+2066…U+2069) and zero-width characters
/// (U+200B…U+200F, U+FEFF). In a file name they can make a log line (or a
/// name in a message) look different from what it is.
pub(crate) fn is_invisible_format(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200b}'..='\u{200f}' | '\u{feff}')
}

/// Character not to be written as-is to the log (nor shown in a name taken
/// from a file: see `library::printable`).
pub(crate) fn needs_escape(c: char) -> bool {
    c.is_control() || is_line_separator(c) || is_invisible_format(c)
}

/// A message stays on one line and without control sequences: newlines,
/// carriage returns, terminal escapes, Unicode line separators (e.g. in a
/// file name) cannot fake log lines or color the terminal; direction
/// controls and zero-width characters cannot disguise the text. They become
/// `\n`, `\r`, `\t` or `\u{…}`.
pub(crate) fn escape_controls(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(needs_escape) {
        return s.into();
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if needs_escape(c) => {
                out.push_str(&format!("\\u{{{:04x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.into()
}

/// Enables the logger (once; later calls do nothing).
pub fn init() {
    static LOGGER: Logger = Logger;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
}

/// Also writes the log to `dir/app.log` (with rotation).
pub fn log_to_dir(dir: &Path) -> std::io::Result<()> {
    let f = RotatingFile::new(dir, MAX_LOG_BYTES, LOG_FILES)?;
    *FILE.lock_ok() = Some(f);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_prefix_keeps_the_newest_of_that_prefix() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("import-{i}.txt")), b"x").unwrap();
        }
        std::fs::write(dir.path().join("verify-0.txt"), b"x").unwrap();
        prune_prefix(dir.path(), "import-", 2).unwrap();
        let mut left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["import-3.txt", "import-4.txt", "verify-0.txt"]);
    }

    #[test]
    fn log_file_rotates_and_keeps_three() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingFile::new(dir.path(), 100, 3).unwrap();
        for i in 0..40 {
            f.write_line(&format!("line {i:03} with a bit of text"))
                .unwrap();
        }
        let names: Vec<_> = (0..4).map(|i| f.path(i).exists()).collect();
        assert_eq!(
            names,
            [true, true, true, false],
            "app.log, app.1.log, app.2.log and nothing else"
        );
        for i in 0..3 {
            assert!(std::fs::metadata(f.path(i)).unwrap().len() <= 100);
        }
        let last = std::fs::read_to_string(f.path(0)).unwrap();
        assert!(last.contains("line 039"));
    }

    #[test]
    fn messages_stay_on_one_line() {
        assert_eq!(escape_controls("a\nb\rc"), "a\\nb\\rc");
        assert_eq!(escape_controls("semplice è già"), "semplice è già");
        assert_eq!(
            escape_controls("x\u{1b}[31my\u{2028}z\u{2029}w\u{85}v\u{7f}\t"),
            "x\\u{001b}[31my\\u{2028}z\\u{2029}w\\u{0085}v\\u{007f}\\t"
        );
        // Text direction and zero-width characters.
        assert_eq!(
            escape_controls("a\u{202e}gpj.exe\u{200b}b\u{2066}c\u{feff}"),
            "a\\u{202e}gpj.exe\\u{200b}b\\u{2066}c\\u{feff}"
        );
    }

    /// A rotation that stops halfway does not overwrite the file it could not
    /// move.
    #[cfg(unix)]
    #[test]
    fn failed_rename_never_overwrites_an_older_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingFile::new(dir.path(), 100, 3).unwrap();
        std::fs::write(f.path(1), b"one\n").unwrap();
        // `app.2.log` is a non-empty folder: it cannot be removed.
        std::fs::create_dir_all(f.path(2).join("x")).unwrap();
        f.write_line("current").unwrap();
        assert!(f.rotate().is_err());
        assert_eq!(std::fs::read(f.path(1)).unwrap(), b"one\n", "app.1 intact");
        assert!(!f.rotating_path().exists(), "app.log back in place");
        assert!(std::fs::read_to_string(f.path(0))
            .unwrap()
            .contains("current"));
        // Writing goes on to the current file.
        f.write_line("again").unwrap();
        assert!(std::fs::read_to_string(f.path(0))
            .unwrap()
            .contains("again"));
    }

    /// A link in place of the log is not followed; an existing log folder
    /// becomes private again.
    #[cfg(unix)]
    #[test]
    fn log_files_never_follow_links_and_dirs_become_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("logs");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let target = base.path().join("elsewhere.txt");
        std::fs::write(&target, b"intact").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("import.txt")).unwrap();
        assert!(write_private(&dir.join("import.txt"), b"x").is_err());
        std::os::unix::fs::symlink(&target, dir.join("app.log")).unwrap();
        assert!(RotatingFile::new(&dir, 100, 3).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"intact");
    }

    /// Rotation that fails: writing goes on to the current file and it is not
    /// retried at every line.
    #[cfg(unix)]
    #[test]
    fn failed_rotation_backs_off_and_keeps_writing() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingFile::new(dir.path(), 50, 3).unwrap();
        f.write_line(&"x".repeat(40)).unwrap();
        std::fs::write(f.path(1), b"one").unwrap();
        std::fs::write(f.path(2), b"two").unwrap();
        // Folder not writable: renaming is not possible.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        f.write_line(&"y".repeat(40)).unwrap();
        let backoff = f.retry_rotate_at;
        f.write_line(&"z".repeat(40)).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(backoff.is_some() && f.rotate_warned);
        assert_eq!(f.retry_rotate_at, backoff, "no new attempt right away");
        let text = std::fs::read_to_string(f.path(0)).unwrap();
        assert!(text.contains(&"y".repeat(40)) && text.contains(&"z".repeat(40)));
        // Older logs are not lost.
        assert_eq!(std::fs::read(f.path(1)).unwrap(), b"one");
        assert_eq!(std::fs::read(f.path(2)).unwrap(), b"two");
    }

    #[test]
    fn log_file_reopens_after_a_failed_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingFile::new(dir.path(), 100, 3).unwrap();
        // File closed (as after a failed rotation): the next line reopens it
        // instead of getting lost.
        f.file = None;
        f.write_line("after").unwrap();
        assert!(std::fs::read_to_string(f.path(0))
            .unwrap()
            .contains("after\n"));
    }

    #[cfg(unix)]
    #[test]
    fn log_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("logs");
        // An existing log with 0.1.4 permissions gets fixed.
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("app.log"), b"old\n").unwrap();
        std::fs::set_permissions(dir.join("app.log"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let f = RotatingFile::new(&dir, 100, 3).unwrap();
        let mode = std::fs::metadata(f.path(0)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // New folder: user only; same for the library logs.
        let fresh = base.path().join("new/logs");
        create_private_dir(&fresh).unwrap();
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        write_private(&fresh.join("import.txt"), b"x").unwrap();
        let mode = std::fs::metadata(fresh.join("import.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}
