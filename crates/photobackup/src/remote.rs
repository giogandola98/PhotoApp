//! Destinazioni della copia di sicurezza: un'interfaccia comune
//! ([`Remote`]) con percorsi relativi separati da `/`, e la cartella locale
//! ([`FsRemote`]: disco esterno, NAS montato, cartella sincronizzata dal
//! cloud). S3, FTP e SFTP arrivano con la stessa interfaccia.

use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Byte letti e scritti a ogni passo nelle copie.
const CHUNK: usize = 1 << 20;

pub trait Remote: Send + Sync {
    /// La destinazione è raggiungibile (disco collegato, server che risponde)?
    fn probe(&self) -> Result<()>;
    /// Dimensione dell'oggetto, `None` se non c'è.
    fn stat(&self, path: &str) -> Result<Option<u64>>;
    /// Scrive tutto `src` in `path` in modo atomico: chi legge vede il file
    /// vecchio o quello nuovo completo, mai uno a metà. Restituisce byte
    /// scritti e BLAKE3 di ciò che è stato inviato.
    fn put(&self, path: &str, src: &mut dyn Read) -> Result<(u64, String)>;
    /// Come `put`, ma la durabilità completa (fino al supporto fisico) può
    /// arrivare solo con il prossimo [`Remote::barrier`]: per i molti file
    /// di un giro, che si registrano come copiati solo dopo la barriera.
    fn put_batched(&self, path: &str, src: &mut dyn Read) -> Result<(u64, String)> {
        self.put(path, src)
    }
    /// Rende durevoli tutte le scritture fatte con `put_batched`.
    fn barrier(&self) -> Result<()> {
        Ok(())
    }
    /// Nessun file né cartella (a parte quelli nascosti) nella radice.
    fn is_empty(&self) -> Result<bool>;
    /// Rilegge l'oggetto dalla destinazione (non da una cache locale, dove
    /// si può) e ne restituisce dimensione e BLAKE3.
    fn read_back(&self, path: &str) -> Result<(u64, String)>;
    /// L'oggetto appena scritto è quello inviato? Di base lo si rilegge
    /// tutto; un servizio che controlla da sé i byte ricevuti (S3 con
    /// `Content-MD5`) può rispondere senza riscaricarlo.
    fn verify(&self, path: &str, size: u64, sent: &str) -> Result<bool> {
        let (n, h) = self.read_back(path)?;
        Ok(n == size && h == sent)
    }
    /// Scarica l'oggetto in `out`.
    fn get(&self, path: &str, out: &mut dyn Write) -> Result<u64>;
    /// File contenuti direttamente in `dir` ("" = radice): nome e dimensione.
    /// Una cartella che non esiste è vuota.
    fn list(&self, dir: &str) -> Result<Vec<(String, u64)>>;
    /// Elimina l'oggetto (nessun errore se non c'è già più).
    fn delete(&self, path: &str) -> Result<()>;
}

/// Controlla un percorso relativo della destinazione: niente percorsi
/// assoluti, `..`, `\`, `:`, caratteri di controllo. Ogni percorso viene dal
/// programma stesso, ma un errore qui non deve mai poter scrivere fuori
/// dalla cartella della copia.
pub fn check_rel(path: &str) -> Result<()> {
    let ok = !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(|c| c.is_control())
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.contains(':'));
    if !ok {
        bail!("percorso non valido nella copia di sicurezza: {path:?}");
    }
    Ok(())
}

/// Copia `src` in `out` calcolando BLAKE3 di ciò che passa.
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

/// Cartella locale: disco esterno, volume di rete montato, cartella di
/// OneDrive/Dropbox/iCloud. `root` è la cartella della copia
/// (`<destinazione>/<Nome>.photoapp`).
pub struct FsRemote {
    root: PathBuf,
    /// Cartelle con file scritti da `put_batched` dopo l'ultima barriera.
    dirty: Mutex<HashSet<PathBuf>>,
    /// La cartella della copia c'era (o è stata creata) durante questo giro:
    /// se poi sparisce, il disco è stato scollegato e non va ricreata.
    root_seen: std::sync::atomic::AtomicBool,
}

/// Prefisso dei file temporanei: comincia con ".tmp" così chi apre la copia
/// come libreria li riconosce come avanzi e li pulisce, e il giro li toglie
/// dalle cartelle degli originali (vedi `engine`).
pub const TEMP_PREFIX: &str = ".tmp-copia-";

/// Alcuni file system (FUSE, certe condivisioni di rete) non supportano la
/// sincronizzazione e rispondono EINVAL o ENOTSUP: lì si va avanti, perché
/// la rilettura dopo la scrittura controlla comunque il file.
fn tolerate_unsupported(r: std::io::Result<()>) -> std::io::Result<()> {
    match r {
        #[cfg(unix)]
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::ENOTSUP)) => {
            log::debug!("sincronizzazione non supportata dalla destinazione: {e}");
            Ok(())
        }
        r => r,
    }
}

/// Rinomina il temporaneo al suo posto. Su Windows un antivirus o il client
/// di sincronizzazione possono tenere aperto per un attimo il file da
/// sostituire ("accesso negato"): si riprova qualche volta.
fn persist(mut tmp: tempfile::NamedTempFile, dest: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match tmp.persist(dest) {
            Ok(_) => return Ok(()),
            Err(e) if cfg!(windows)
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

    /// La cartella della copia c'è, o la si crea (non ricorsivamente) se la
    /// cartella che la contiene esiste. Se c'era ed è sparita a metà giro
    /// (disco o NAS scollegato, punto di montaggio vuoto) non si ricrea:
    /// tutto il resto finirebbe sul disco di sistema.
    fn ensure_root(&self) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.root.is_dir() {
            self.root_seen.store(true, Ordering::Relaxed);
            return Ok(());
        }
        let parent_ok = self.root.parent().is_some_and(|p| p.is_dir());
        if self.root_seen.load(Ordering::Relaxed) || !parent_ok {
            log::warn!("{} sparita durante il giro", self.root.display());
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
        let dir = dest.parent().context("cartella")?;
        // Solo sotto una cartella della copia che esiste già: vedi `ensure_root`.
        self.ensure_root()?;
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .suffix(".tmp")
            .tempfile_in(dir)?;
        let res = pump(src, tmp.as_file_mut())?;
        if batched {
            // Fino alla cache del disco; la barriera la svuota (macOS).
            tolerate_unsupported(photocore::store::sync_file(tmp.as_file()))?;
        } else {
            tolerate_unsupported(photocore::store::full_sync(tmp.as_file()))?;
        }
        persist(tmp, &dest)?;
        if !batched {
            photocore::store::sync_dir(dir);
        } else {
            self.dirty
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(dir.to_path_buf());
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

/// Apre un file per rileggerlo dal disco e non dalla cache del sistema
/// (macOS: F_NOCACHE), così la verifica controlla davvero ciò che è scritto.
/// Altrove i dati letti subito dopo la scrittura possono venire dalla cache:
/// la verifica controlla comunque che il file completo sia al suo posto.
fn open_uncached(path: &Path) -> std::io::Result<File> {
    let f = File::open(path)?;
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: descrittore valido per tutta la durata di `f`.
        if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1) } == -1 {
            // Si rilegge lo stesso, magari dalla cache: lo si annota.
            log::debug!(
                "rilettura senza F_NOCACHE: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(f)
}

impl Remote for FsRemote {
    fn probe(&self) -> Result<()> {
        // La cartella che contiene la copia deve esserci: se il disco non è
        // collegato non si crea nulla al suo posto (finirebbe sul disco di
        // sistema, in un punto di montaggio vuoto).
        let parent = self.root.parent().context("cartella della copia")?;
        if !parent.is_dir() {
            log::info!("{} non raggiungibile", parent.display());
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
        let dirs: Vec<PathBuf> = self
            .dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        if dirs.is_empty() {
            return Ok(());
        }
        // Le rinomine dei file del blocco: una sincronizzazione per cartella
        // invece che una per file.
        for d in &dirs {
            photocore::store::sync_dir(d);
        }
        // Su macOS un solo F_FULLFSYNC svuota poi la cache del disco per
        // tutti i file e le cartelle scritti prima (come
        // `durability_barrier` dello store). Altrove il contenuto di ogni
        // file è già durevole (`sync_all`).
        #[cfg(target_os = "macos")]
        {
            let res = File::open(&dirs[0]).and_then(|d| photocore::store::full_sync(&d));
            if let Err(e) = tolerate_unsupported(res) {
                // Le cartelle tornano da sincronizzare: niente si registra
                // come copiato finché la barriera non riesce.
                self.dirty
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend(dirs);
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
        match fs::remove_file(&p) {
            Ok(()) => {
                if let Some(d) = p.parent() {
                    photocore::store::sync_dir(d);
                }
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// Destinazione in memoria con guasti a comando, per i test del motore.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct FakeRemote {
        pub files: Mutex<BTreeMap<String, Vec<u8>>>,
        /// Destinazione non raggiungibile.
        pub offline: AtomicBool,
        /// Numero (da 1, contando tutte le scritture) della scrittura che
        /// salva un byte diverso da quello inviato; 0 = nessuna.
        pub corrupt_put_at: AtomicUsize,
        /// Dopo quante scritture riuscite le altre falliscono (0 = mai).
        pub fail_after_puts: AtomicUsize,
        /// Le eliminazioni falliscono (file bloccato o in sola lettura).
        pub fail_deletes: AtomicBool,
        /// `list` fallisce con la destinazione raggiungibile.
        pub fail_list: AtomicBool,
        /// Dopo quante scritture la copia viene aperta come libreria
        /// (compare il marcatore "staccata"); 0 = mai.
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
                bail!("scrittura interrotta");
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
            Ok(self.files.lock().unwrap().keys().all(|k| k.starts_with('.')))
        }
        fn read_back(&self, path: &str) -> Result<(u64, String)> {
            self.up()?;
            let files = self.files.lock().unwrap();
            let d = files.get(path).context("non trovato")?;
            Ok((d.len() as u64, blake3::hash(d).to_hex().to_string()))
        }
        fn get(&self, path: &str, out: &mut dyn Write) -> Result<u64> {
            self.up()?;
            let files = self.files.lock().unwrap();
            let d = files.get(path).context("non trovato")?;
            out.write_all(d)?;
            Ok(d.len() as u64)
        }
        fn list(&self, dir: &str) -> Result<Vec<(String, u64)>> {
            self.up()?;
            if self.fail_list.load(Ordering::SeqCst) {
                anyhow::bail!("elenco non riuscito");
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
                anyhow::bail!("accesso negato");
            }
            self.files.lock().unwrap().remove(path);
            self.deletes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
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
        let (n, h) = r.put("originals/ab/x", &mut &b"ciao"[..]).unwrap();
        assert_eq!(n, 4);
        assert!(!r.is_empty().unwrap());
        r.put_batched("originals/cd/y", &mut &b"ciao"[..]).unwrap();
        r.barrier().unwrap();
        assert_eq!(r.stat("originals/cd/y").unwrap(), Some(4));
        assert_eq!(r.read_back("originals/ab/x").unwrap(), (4, h));
        assert_eq!(r.stat("originals/ab/x").unwrap(), Some(4));
        assert_eq!(r.list("originals/ab").unwrap(), vec![("x".to_string(), 4)]);
        // Nessun temporaneo rimasto.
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
        let r = FsRemote::new(dir.path().join("Disco/L.photoapp"));
        assert!(r.probe().is_err());
    }

    #[test]
    fn fs_copy_folder_not_recreated_if_it_vanishes_mid_run() {
        // Disco scollegato a metà giro: resta il punto di montaggio vuoto.
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("nas");
        fs::create_dir_all(&mount).unwrap();
        let r = FsRemote::new(mount.join("L.photoapp"));
        r.put("originals/ab/x", &mut &b"ciao"[..]).unwrap();
        fs::remove_dir_all(mount.join("L.photoapp")).unwrap();
        let err = r.put("originals/cd/y", &mut &b"ciao"[..]).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<crate::engine::BackupError>(),
            Some(crate::engine::BackupError::Unreachable)
        ));
        assert!(!mount.join("L.photoapp").exists());
    }

    #[test]
    fn fs_copy_folder_created_only_inside_an_existing_folder() {
        let dir = tempfile::tempdir().unwrap();
        // La cartella che la contiene non c'è (disco non collegato): niente.
        let r = FsRemote::new(dir.path().join("Disco/L.photoapp"));
        assert!(r.put_batched("library.db", &mut &b"x"[..]).is_err());
        assert!(!dir.path().join("Disco").exists());
        // C'è: la cartella della copia nasce al primo file.
        let r = FsRemote::new(dir.path().join("L.photoapp"));
        r.put_batched("originals/ab/x", &mut &b"x"[..]).unwrap();
        assert!(dir.path().join("L.photoapp/originals/ab/x").exists());
    }
}
