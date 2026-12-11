//! Registro minimo: i `log::warn!` del motore (file illeggibili, cache non
//! rigenerate…) vanno su stderr e, una volta indicata la cartella, anche in
//! un file che ruota da solo (`app.log`, `app.1.log`, `app.2.log`, 1 MB
//! ciascuno), così restano anche quando l'app non è avviata da un terminale.
//! Nessuna dipendenza in più.

use log::{Level, LevelFilter, Log, Metadata, Record};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Dimensione oltre la quale il file di registro ruota.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// File tenuti in tutto (quello attuale più i precedenti).
pub const LOG_FILES: usize = 3;

/// Dopo una rotazione non riuscita, per quanto non la si riprova (si
/// continua a scrivere sul file attuale).
const ROTATE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60);

/// File di registro che ruota per dimensione.
pub struct RotatingFile {
    dir: PathBuf,
    max: u64,
    keep: usize,
    file: Option<File>,
    size: u64,
    /// Prossimo tentativo di rotazione dopo una non riuscita.
    retry_rotate_at: Option<std::time::Instant>,
    /// L'avviso di rotazione non riuscita è già stato dato (una volta sola).
    rotate_warned: bool,
}

/// Cartella leggibile solo dall'utente (0700 su Unix, anche se esisteva
/// già con altri permessi): i registri contengono percorsi e nomi dei file.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Solo una cartella vera: un collegamento al suo posto non si segue.
        let md = std::fs::symlink_metadata(dir)?;
        if !md.is_dir() {
            return Err(std::io::Error::other(format!(
                "{}: non è una cartella",
                dir.display()
            )));
        }
        // Su FAT/exFAT e su alcune condivisioni di rete i permessi non si
        // cambiano: il registro si scrive lo stesso, è più utile di niente.
        if md.permissions().mode() & 0o777 != 0o700 {
            if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
                eprintln!("{}: permessi non cambiati: {e}", dir.display());
            }
        }
    }
    Ok(())
}

/// Opzioni per aprire un file di registro: leggibile solo dall'utente alla
/// creazione e, su Unix, mai attraverso un collegamento simbolico (un
/// collegamento messo al posto del registro farebbe scrivere altrove).
/// Su Windows i collegamenti richiedono privilegi che l'utente di solito
/// non ha: si aprono normalmente.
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

/// Rende un file leggibile solo dall'utente (0600 su Unix), anche se esisteva
/// già con altri permessi (es. registri scritti dalla 0.1.4).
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

/// Scrive un file di registro (da capo) leggibile solo dall'utente.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = log_open_options()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    // Permessi non modificabili (FAT/exFAT, alcune condivisioni): si scrive lo stesso.
    if let Err(e) = make_private(&f) {
        eprintln!("{}: permessi non cambiati: {e}", path.display());
    }
    f.write_all(data)?;
    f.flush()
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

    /// `app.log` (indice 0), `app.1.log`, `app.2.log`…
    pub fn path(&self, index: usize) -> PathBuf {
        if index == 0 {
            self.dir.join("app.log")
        } else {
            self.dir.join(format!("app.{index}.log"))
        }
    }

    fn open(&mut self) -> std::io::Result<()> {
        // Il registro può contenere percorsi e nomi dei file: leggibile solo
        // dall'utente, mai attraverso un collegamento.
        let mut f = log_open_options()
            .create(true)
            .append(true)
            .open(self.path(0))?;
        // Il modo vale solo per un file nuovo: uno esistente si corregge.
        if let Err(e) = make_private(&f) {
            let _ = writeln!(std::io::stderr(), "permessi del registro non corretti: {e}");
        }
        // Dimensione sconosciuta: si prende la posizione di fine; se nemmeno
        // quella si legge, il file si considera pieno (la rotazione resta attiva).
        self.size = f
            .metadata()
            .map(|m| m.len())
            .or_else(|_| std::io::Seek::seek(&mut f, std::io::SeekFrom::End(0)))
            .unwrap_or(self.max);
        self.file = Some(f);
        Ok(())
    }

    /// Sposta ogni file di un posto (il più vecchio si perde) e ricomincia.
    /// Prima `app.log` si rinomina in un nome temporaneo: se non si può
    /// (es. aperto da un altro programma su Windows) non si tocca nulla, e i
    /// registri più vecchi non si perdono a ogni tentativo. Poi il più
    /// vecchio si toglie e gli altri scalano; al primo errore ci si ferma (un
    /// file non spostato non viene mai sovrascritto) e il temporaneo torna
    /// `app.log`. Un temporaneo rimasto da una rotazione interrotta prende il
    /// posto di `app.1.log` al prossimo giro. L'errore torna al chiamante,
    /// dopo aver riaperto comunque il file attuale.
    fn rotate(&mut self) -> std::io::Result<()> {
        // Su Windows un file aperto non si rinomina: prima si chiude.
        self.file = None;
        let res = self.shift();
        self.open()?;
        res
    }

    /// Temporaneo di `app.log` durante la rotazione.
    fn rotating_path(&self) -> PathBuf {
        self.dir.join("app.log.rotating")
    }

    fn shift(&self) -> std::io::Result<()> {
        let missing_ok = |r: std::io::Result<()>| match r {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        let tmp = self.rotating_path();
        // Un solo file in tutto: si ricomincia da capo.
        if self.keep == 1 {
            return missing_ok(std::fs::remove_file(self.path(0)));
        }
        let leftover = std::fs::symlink_metadata(&tmp).is_ok();
        if !leftover {
            match std::fs::rename(self.path(0), &tmp) {
                Ok(()) => {}
                // Niente da ruotare.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        // Al primo errore il temporaneo torna al suo posto (se `app.log` non
        // è stato ricreato nel frattempo: allora resta per il prossimo giro).
        let undo = |e: std::io::Error| {
            if !leftover {
                let _ = std::fs::rename(&tmp, self.path(0));
            }
            Err(e)
        };
        if let Err(e) = missing_ok(std::fs::remove_file(self.path(self.keep - 1))) {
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

    /// Scrive una riga con una sola `write_all` (riga e a capo insieme: con
    /// più processi o thread le righe non si mescolano). Se la rotazione non
    /// è riuscita, o il file non si era aperto, si riprova ad aprirlo.
    pub fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        let due = self
            .retry_rotate_at
            .is_none_or(|t| std::time::Instant::now() >= t);
        if self.size + line.len() as u64 + 1 > self.max && self.size > 0 && due {
            // Rotazione fallita (es. file aperto da un altro programma su
            // Windows): si continua sul file attuale, riaperto qui sotto, e
            // si riprova più tardi. L'avviso si dà una volta sola.
            match self.rotate() {
                Ok(()) => self.retry_rotate_at = None,
                Err(e) => {
                    self.retry_rotate_at = Some(std::time::Instant::now() + ROTATE_BACKOFF);
                    if !self.rotate_warned {
                        self.rotate_warned = true;
                        let _ = writeln!(
                            std::io::stderr(),
                            "rotazione del registro non riuscita: {e}"
                        );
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
        // Del motore anche le informazioni; delle librerie solo gli avvisi.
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
        // `writeln!` e non `eprintln!`: uno stderr chiuso non è un panico.
        let _ = writeln!(std::io::stderr(), "{line}");
        let mut g = FILE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = g.as_mut() {
            let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = f.write_line(&format!("{stamp} {line}"));
        }
    }

    fn flush(&self) {
        if let Some(f) = FILE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|r| r.file.as_mut())
        {
            let _ = f.flush();
        }
    }
}

/// Separatori di riga Unicode che `char::is_control` non copre (U+0085 sì,
/// ma lo si elenca per chiarezza).
fn is_line_separator(c: char) -> bool {
    matches!(c, '\u{2028}' | '\u{2029}' | '\u{85}')
}

/// Caratteri invisibili che cambiano come appare il testo: controlli della
/// direzione (U+202A…U+202E, U+2066…U+2069) e caratteri di larghezza zero
/// (U+200B…U+200F, U+FEFF). In un nome di file possono far sembrare una
/// riga del registro (o un nome in un messaggio) diversa da com'è.
pub(crate) fn is_invisible_format(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200b}'..='\u{200f}' | '\u{feff}')
}

/// Carattere da non scrivere così com'è nel registro.
fn needs_escape(c: char) -> bool {
    c.is_control() || is_line_separator(c) || is_invisible_format(c)
}

/// Un messaggio resta su una riga e senza sequenze di controllo: a capo,
/// ritorni di carrello, escape del terminale, separatori di riga Unicode
/// (es. in un nome di file) non possono fingere righe del registro né
/// colorare il terminale; i controlli della direzione e i caratteri di
/// larghezza zero non possono travestire il testo. Diventano `\n`, `\r`,
/// `\t` o `\u{…}`.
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

/// Attiva il registro (una volta; le chiamate successive non fanno nulla).
pub fn init() {
    static LOGGER: Logger = Logger;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
}

/// Scrive il registro anche in `dir/app.log` (con rotazione).
pub fn log_to_dir(dir: &Path) -> std::io::Result<()> {
    let f = RotatingFile::new(dir, MAX_LOG_BYTES, LOG_FILES)?;
    *FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_file_rotates_and_keeps_three() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingFile::new(dir.path(), 100, 3).unwrap();
        for i in 0..40 {
            f.write_line(&format!("riga {i:03} con un po' di testo"))
                .unwrap();
        }
        let names: Vec<_> = (0..4).map(|i| f.path(i).exists()).collect();
        assert_eq!(
            names,
            [true, true, true, false],
            "app.log, app.1.log, app.2.log e basta"
        );
        for i in 0..3 {
            assert!(std::fs::metadata(f.path(i)).unwrap().len() <= 100);
        }
        let last = std::fs::read_to_string(f.path(0)).unwrap();
        assert!(last.contains("riga 039"));
    }

    #[test]
    fn messages_stay_on_one_line() {
        assert_eq!(escape_controls("a\nb\rc"), "a\\nb\\rc");
        assert_eq!(escape_controls("semplice è già"), "semplice è già");
        assert_eq!(
            escape_controls("x\u{1b}[31my\u{2028}z\u{2029}w\u{85}v\u{7f}\t"),
            "x\\u{001b}[31my\\u{2028}z\\u{2029}w\\u{0085}v\\u{007f}\\t"
        );
        // Direzione del testo e caratteri di larghezza zero.
        assert_eq!(
            escape_controls("a\u{202e}gpj.exe\u{200b}b\u{2066}c\u{feff}"),
            "a\\u{202e}gpj.exe\\u{200b}b\\u{2066}c\\u{feff}"
        );
    }

    /// Una rotazione che si ferma a metà non sovrascrive il file che non è
    /// riuscita a spostare.
    #[cfg(unix)]
    #[test]
    fn failed_rename_never_overwrites_an_older_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingFile::new(dir.path(), 100, 3).unwrap();
        std::fs::write(f.path(1), b"uno\n").unwrap();
        // `app.2.log` è una cartella non vuota: non si toglie.
        std::fs::create_dir_all(f.path(2).join("x")).unwrap();
        f.write_line("attuale").unwrap();
        assert!(f.rotate().is_err());
        assert_eq!(std::fs::read(f.path(1)).unwrap(), b"uno\n", "app.1 intatto");
        assert!(!f.rotating_path().exists(), "app.log tornato al suo posto");
        assert!(std::fs::read_to_string(f.path(0))
            .unwrap()
            .contains("attuale"));
        // Si continua a scrivere sul file attuale.
        f.write_line("ancora").unwrap();
        assert!(std::fs::read_to_string(f.path(0))
            .unwrap()
            .contains("ancora"));
    }

    /// Un collegamento al posto del registro non si segue; una cartella dei
    /// registri esistente torna privata.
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
        let target = base.path().join("altrove.txt");
        std::fs::write(&target, b"intatto").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("import.txt")).unwrap();
        assert!(write_private(&dir.join("import.txt"), b"x").is_err());
        std::os::unix::fs::symlink(&target, dir.join("app.log")).unwrap();
        assert!(RotatingFile::new(&dir, 100, 3).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"intatto");
    }

    /// Rotazione che non riesce: si continua sul file attuale e non la si
    /// riprova a ogni riga.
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
        std::fs::write(f.path(1), b"uno").unwrap();
        std::fs::write(f.path(2), b"due").unwrap();
        // Cartella non scrivibile: rinominare non si può.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        f.write_line(&"y".repeat(40)).unwrap();
        let backoff = f.retry_rotate_at;
        f.write_line(&"z".repeat(40)).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(backoff.is_some() && f.rotate_warned);
        assert_eq!(f.retry_rotate_at, backoff, "nessun nuovo tentativo subito");
        let text = std::fs::read_to_string(f.path(0)).unwrap();
        assert!(text.contains(&"y".repeat(40)) && text.contains(&"z".repeat(40)));
        // I registri più vecchi non si perdono.
        assert_eq!(std::fs::read(f.path(1)).unwrap(), b"uno");
        assert_eq!(std::fs::read(f.path(2)).unwrap(), b"due");
    }

    #[test]
    fn log_file_reopens_after_a_failed_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingFile::new(dir.path(), 100, 3).unwrap();
        // File chiuso (come dopo una rotazione non riuscita): la riga
        // successiva lo riapre invece di perdersi.
        f.file = None;
        f.write_line("dopo").unwrap();
        assert!(std::fs::read_to_string(f.path(0))
            .unwrap()
            .contains("dopo\n"));
    }

    #[cfg(unix)]
    #[test]
    fn log_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("logs");
        // Un registro già esistente con i permessi della 0.1.4 si corregge.
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("app.log"), b"vecchio\n").unwrap();
        std::fs::set_permissions(dir.join("app.log"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let f = RotatingFile::new(&dir, 100, 3).unwrap();
        let mode = std::fs::metadata(f.path(0)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // Cartella nuova: solo per l'utente; così anche i registri della libreria.
        let fresh = base.path().join("nuova/logs");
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
