//! Una libreria è una cartella autosufficiente (spostabile su un disco esterno):
//!
//! ```text
//! Foto.photoapp/
//!   library.db          catalogo SQLite
//!   originals/ab/<hash> originali (eventualmente compressi lossless)
//!   cache/thumbs/…      miniature, rigenerabili
//!   cache/previews/…    anteprime grandi, rigenerabili
//!   edits/<id>/…        copie di lavoro e file di modifiche degli editor esterni
//!   backups/            copie del solo catalogo (mai originali né cache)
//!   logs/               registri di import, verifiche e app
//!   library.lock        chi ha la libreria aperta (pid e computer)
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
    /// Connessioni di sola lettura per le richieste dell'interfaccia.
    /// Dichiarate prima di `db`, quindi chiuse prima: l'ultima connessione a
    /// chiudersi è quella di scrittura, che riporta il WAL nel catalogo e
    /// toglie `-wal` e `-shm` (una di sola lettura non può farlo).
    readers: Vec<Mutex<Db>>,
    /// Unica connessione di scrittura.
    db: Mutex<Db>,
    pub store: BlobStore,
    /// Import (condiviso) ed eliminazione definitiva (esclusiva) non si
    /// sovrappongono: un import che trova un originale già presente non deve
    /// vederselo cancellare da un purge prima di aver scritto il catalogo.
    store_gate: RwLock<()>,
    /// Anteprime grandi create da quando la libreria è aperta: ogni tanto
    /// si controlla lo spazio della loro cache.
    previews_made: AtomicUsize,
    /// Righe scritte dalla connessione di scrittura fino all'ultimo backup
    /// automatico (o all'apertura): se il contatore è cresciuto il catalogo è
    /// cambiato.
    changes_mark: AtomicU64,
    /// Stato del raggruppamento dei volti tenuto tra un'analisi e l'altra
    /// (con il contatore delle modifiche alle persone a cui vale): i volti
    /// senza persona non si riconfrontano tutti tra loro a ogni import.
    face_cluster: Mutex<Option<(u64, faces::Clusterer)>>,
    /// Volti eliminati mentre un'analisi tiene il raggruppamento fuori da
    /// `face_cluster` (`Some` per tutta l'analisi): l'analisi li toglie dal
    /// suo raggruppamento a ogni blocco e prima di rimetterlo in cache. Si
    /// prende sempre dopo `face_cluster`, mai al contrario.
    face_forget_pending: Mutex<Option<Vec<crate::db::RemovedFace>>>,
    /// Blocco della libreria (un solo processo alla volta), condiviso tra
    /// le aperture nello stesso processo. Dichiarato dopo le connessioni:
    /// l'istanza smette di contare tra quelle in vita (vedi
    /// `LibraryLock::live`) solo dopo averle chiuse tutte.
    lock: LiveLock,
    /// Un backup del catalogo alla volta (automatico, prima di un import,
    /// manuale): due `VACUUM INTO` insieme raddoppiano lavoro e spazio.
    backup_gate: Mutex<()>,
    /// La libreria sta per essere chiusa o il suo catalogo sostituito
    /// (ripristino di un backup): la manutenzione ancora in corso su questa
    /// istanza non deve più eliminare, pulire né fare backup.
    closed: AtomicBool,
    /// Generazione del catalogo all'apertura (vedi `catalog_generation`):
    /// se nel frattempo è stato sostituito, alla chiusura non si scrive nulla.
    generation: u64,
    /// Istanza lasciata andare (chiusura non riuscita in tempo, al suo posto
    /// ne è stata aperta un'altra sulla stessa cartella): alla fine non
    /// chiude la sessione, che ora è di quella nuova.
    abandoned: AtomicBool,
    /// Valore casuale scelto all'apertura (vedi `catalog_mark`).
    session: u64,
}

/// Fine di un'analisi dei volti, comunque vada: i volti eliminati non si
/// accumulano più (il raggruppamento non rimesso in cache si ricostruisce
/// dal catalogo).
struct PendingForgetGuard<'a>(&'a Library);

impl Drop for PendingForgetGuard<'_> {
    fn drop(&mut self) {
        *self.0.forget_pending() = None;
    }
}

/// File su disco con i byte originali; se temporaneo viene cancellato al drop.
pub struct Materialized {
    pub path: PathBuf,
    _tmp: Option<tempfile::TempPath>,
}

/// Spazio massimo della cache delle anteprime grandi (si rigenerano).
pub const PREVIEW_CACHE_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// Elementi eliminati per volta svuotando il cestino (vedi `empty_trash`).
const EMPTY_TRASH_BATCH: usize = 500;

/// Ogni quante anteprime nuove si controlla lo spazio della loro cache.
const PREVIEW_TRIM_EVERY: usize = 200;

/// Lato lungo dell'immagine su cui si calcola il miglioramento automatico
/// quando manca la miniatura di base: basta per le statistiche.
const AUTO_SIZE: u32 = 768;

/// Resoconto del miglioramento automatico di più elementi.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AutoReport {
    pub total: usize,
    pub done: usize,
    /// Video, che non hanno regolazioni.
    pub skipped: usize,
    pub failed: usize,
    /// I primi errori (al massimo 100), con il nome del file.
    pub errors: Vec<String>,
    pub cancelled: bool,
}

/// Copie di lavoro degli editor esterni non toccate da così tanto vengono
/// tolte (si ricreano dall'originale quando servono; vedi
/// `Library::expire_edit_copies` per cosa resta).
pub const EDIT_COPY_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(14 * 86_400);

/// File temporanei più vecchi di così sono resti di operazioni interrotte.
const STALE_TEMP_SECS: u64 = 3600;

/// Etichetta del backup fatto prima del ripristino di un altro (nome dei
/// file su disco: non va cambiata).
const BACKUP_BEFORE_RESTORE: &str = "prima-del-ripristino";

/// Ogni quanto si fa il backup automatico del catalogo (se è cambiato).
pub const AUTO_BACKUP_EVERY: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Chiavi in `meta`: il catalogo è cambiato dopo l'ultimo backup automatico
/// ("1"/"0"); una sessione è aperta ("1" all'apertura, "0" alla chiusura:
/// se all'apertura vale ancora "1" l'app si è chiusa male).
const META_CHANGED: &str = "changed_since_auto_backup";
const META_SESSION: &str = "session_open";

/// Oltre questa memoria lo stato del raggruppamento dei volti non si tiene
/// tra un'analisi e l'altra (si ricostruisce dal catalogo).
const FACE_CACHE_MAX_BYTES: usize = 200 * 1024 * 1024;

/// Chiavi in `meta` sui backup automatici non riusciti: l'ultimo errore e
/// quanti di fila. L'età dell'ultimo riuscito si legge dai file nella
/// cartella dei backup (vedi `newest_auto_backup_age`).
const META_AUTO_BACKUP_ERROR: &str = "auto_backup_error";
const META_AUTO_BACKUP_FAILURES: &str = "auto_backup_failures";

/// Senza un backup automatico riuscito da più di così, e con backup falliti,
/// l'interfaccia avvisa.
pub const AUTO_BACKUP_WARN_AFTER: std::time::Duration = std::time::Duration::from_secs(3 * 86_400);

/// Generazioni dei cataloghi aperti in questo processo, per cartella della
/// libreria: il ripristino di un backup la fa avanzare, così un'istanza
/// vecchia ancora in vita sa che il file non è più il suo.
static CATALOG_GENERATIONS: Mutex<Vec<(PathBuf, u64)>> = Mutex::new(Vec::new());

fn catalog_key(root: &Path) -> PathBuf {
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}

/// Segno nella cache: miniature e ritagli dei volti rotti dalla 0.1.4 alla
/// 0.1.5 già tolti. Il nome cambia se cambia ciò che la pulizia toglie.
const THUMB_FIX_MARKER: &str = "cache/.thumbs-huffman-fix-2";

/// Nome di una miniatura derivata, da togliere nella pulizia una tantum:
/// `<hash>-<versione>.jpg` (con regolazioni) e, se `all`, anche
/// `<hash>.jpg`. Il filtro è stretto: niente che l'app non abbia scritto.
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

/// Toglie, una volta sola, ciò che le versioni dalla 0.1.4 alla 0.1.5
/// ricavavano rileggendo miniature con il decodificatore di `image` (righe
/// verdi): miniature con regolazioni (`<hash>-<versione>.jpg`), tutte le
/// miniature piccole (a volte ricavate dalla normale) e i ritagli dei volti.
/// Si rigenerano quando servono. Le miniature normali di base restano: il
/// loro contenuto è corretto. Tocca solo la cache, mai originali o
/// catalogo, e non segue collegamenti simbolici.
fn drop_unreadable_thumb_derivatives(root: &Path) {
    let marker = root.join(THUMB_FIX_MARKER);
    if marker.exists() {
        return;
    }
    let mut ok = true;
    // Errori di lettura: la cartella che manca va bene, il resto no (si
    // riprova alla prossima apertura invece di scrivere il segno).
    let mut read = |p: &Path| match std::fs::read_dir(p) {
        Ok(it) => it.filter_map(|e| e.map_err(|_| ok = false).ok()).collect::<Vec<_>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            log::warn!("cache delle miniature non letta ({}): {e}", p.display());
            ok = false;
            Vec::new()
        }
    };
    let mut doomed = Vec::new();
    for (cache, all) in [("cache/thumbs", false), ("cache/thumbs-s", true)] {
        let dir = root.join(cache);
        // `symlink_metadata` e `DirEntry::file_type` non seguono i
        // collegamenti: una cartella collegata altrove non si tocca.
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
        log::warn!("{failed} miniature da rigenerare non tolte");
        ok = false;
    }
    match std::fs::remove_dir_all(root.join("cache/faces")) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            log::warn!("ritagli dei volti non tolti: {e}");
            ok = false;
        }
    }
    // Se qualcosa non si è tolto si riprova alla prossima apertura.
    if ok {
        if let Err(e) = std::fs::write(&marker, b"") {
            log::warn!("segno della pulizia delle miniature non scritto: {e}");
        }
    }
}

/// Generazione attuale del catalogo di `root`.
fn catalog_generation(root: &Path) -> u64 {
    let key = catalog_key(root);
    let g = CATALOG_GENERATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.iter().find(|(k, _)| *k == key).map_or(0, |(_, v)| *v)
}

/// Il catalogo di `root` è stato sostituito.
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

/// Miniatura della cache già pronta. Se c'è ma non si legge (file troncato
/// da un arresto, formato inatteso) si toglie, così si rigenera invece di
/// fallire a ogni richiesta: è solo cache.
fn open_cached_or_drop(p: &Path) -> Option<image::DynamicImage> {
    if !thumbs::usable(p) {
        return None;
    }
    match thumbs::open_cached(p) {
        Ok(img) => Some(img),
        Err(e) => {
            log::warn!("miniatura illeggibile {}, si rifà: {e:#}", p.display());
            let _ = std::fs::remove_file(p);
            None
        }
    }
}

impl Library {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(root.join("cache"))?;
        // Prima di tutto il blocco: un altro processo potrebbe lavorarci.
        // Da qui l'istanza conta tra quelle in vita (vedi `LibraryLock::live`);
        // se l'apertura non riesce smette di contare quando `lock` si chiude.
        let lock = LibraryLock::acquire(&root)?;
        // File preparati per condividere (copie di foto dell'utente): tolti
        // alla prossima apertura della libreria; ogni condivisione toglie
        // anche quelli di più di un'ora prima (vedi `share.rs` dell'app).
        match std::fs::remove_dir_all(root.join("cache").join("share")) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("cartella delle condivisioni non svuotata: {e}"),
        }
        // Generazione letta subito, prima di aprire il catalogo: un ripristino
        // che lo sostituisce da qui in poi la fa avanzare, e questa istanza
        // lo saprà (vedi `is_closed`).
        let generation = catalog_generation(&root);
        let path = root.join("library.db");
        // Una copia di sicurezza ancora senza catalogo (primo giro non
        // finito) non si apre: diventerebbe una libreria vuota con gli
        // originali sparsi.
        if root.join(BACKUP_MARKER).exists() && !path.exists() {
            anyhow::bail!("{}", tr!(BackupMirrorIncomplete));
        }
        // Dopo il rifiuto qui sopra: una copia che non si apre resta com'è.
        drop_unreadable_thumb_derivatives(&root);
        let db = Db::open(&path).context(tr!(OpeningCatalog))?;
        detach_backup_mirror(&root, &db)?;
        // Prima di ogni altra attività (nessun lettore ancora aperto): un
        // catalogo con molto spazio libero dopo grandi eliminazioni si compatta.
        match db.vacuum_if_fragmented() {
            Ok(true) => log::info!("catalogo compattato"),
            Ok(false) => {}
            Err(e) => log::warn!("compattazione del catalogo non riuscita: {e:#}"),
        }
        // Chiusura mancata la volta scorsa: le modifiche di quella sessione
        // non sono state contate, si considera il catalogo cambiato.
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
                // Casuale per ogni apertura (vedi `catalog_mark`).
                use std::hash::{BuildHasher, Hasher};
                std::collections::hash_map::RandomState::new().build_hasher().finish()
            },
        })
    }

    /// Impronta dello stato del catalogo: cambia a ogni scrittura fatta da
    /// questa istanza (e a ogni apertura). Due valori uguali vogliono dire
    /// catalogo non cambiato nel frattempo; scritture di altri processi
    /// sulla stessa libreria non si vedono (non ce ne sono: vedi `lock`).
    pub fn catalog_mark(&self) -> String {
        format!("{:016x}:{}", self.session, self.db().total_changes())
    }

    /// Lavori da fare dopo l'apertura, da chiamare in background (l'apertura
    /// resta rapida, anche all'avvio dell'app): copie di lavoro spostate da
    /// `cache/edit` (vedi `migrate_edit_dir`) e originali eliminati rimasti
    /// sul disco (vedi `retry_pending_deletes`). Niente se la libreria è
    /// già in chiusura. Restituisce gli originali cancellati.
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
            log::info!("{n} originali eliminati rimasti sul disco cancellati");
        }
        n
    }

    /// Lascia andare questa istanza (vedi `abandoned`): la chiude e alla
    /// fine non scrive più la chiusura della sessione.
    pub fn abandon(&self) {
        self.abandoned.store(true, Ordering::SeqCst);
        self.close();
    }

    /// Cartella delle copie di lavoro per gli editor esterni e dei loro file
    /// di modifiche (fuori da `cache/`, che resta tutta rigenerabile).
    pub fn edits_dir(&self) -> PathBuf {
        self.root.join("edits")
    }

    /// Il catalogo è cambiato dopo l'ultimo backup automatico?
    fn changed_since_auto_backup(&self) -> bool {
        let db = self.db();
        db.meta_get(META_CHANGED).ok().flatten().as_deref() != Some("0")
            || db.total_changes() > self.changes_mark.load(Ordering::SeqCst)
    }

    /// Età del backup automatico più recente (`None` se non ce n'è). Un
    /// backup con la data nel futuro (orologio spostato) non conta come
    /// recente.
    fn newest_auto_backup_age(&self) -> Option<std::time::Duration> {
        let dir = crate::db::backup_dir(&self.db_path());
        let suffix = format!("-{}.db", crate::db::AUTO_BACKUP_LABEL);
        self.backups()
            .into_iter()
            .filter(|(n, _)| n.ends_with(&suffix))
            .filter_map(|(n, _)| {
                std::fs::metadata(dir.join(n))
                    .and_then(|m| m.modified())
                    .ok()
            })
            .filter_map(|t| t.elapsed().ok())
            .min()
    }

    /// C'è un backup automatico delle ultime 24 ore e da allora il catalogo
    /// non è cambiato: il backup prima di un import piccolo si può saltare
    /// (vedi `import::ImportGuard`).
    pub fn recent_auto_backup(&self) -> bool {
        self.newest_auto_backup_age()
            .is_some_and(|a| a < AUTO_BACKUP_EVERY)
            && !self.changed_since_auto_backup()
    }

    /// Copia del catalogo nella cartella dei backup, uno alla volta (vedi
    /// `backup_gate`), su una connessione propria: l'interfaccia non aspetta.
    pub fn backup_catalog(&self, label: &str) -> Result<PathBuf> {
        let _gate = self.backup_gate.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.db_path();
        Db::open_reader(&path)?.backup(&path, label)
    }

    /// Copia coerente del catalogo in `dest` (che non deve esistere), per la
    /// copia di sicurezza: `VACUUM INTO` da una connessione propria di sola
    /// lettura, poi controllo di integrità della copia. Una copia che non lo
    /// supera viene tolta e il giro si ferma: mai mandare altrove un catalogo
    /// rovinato. Uno alla volta con gli altri backup (vedi `backup_gate`).
    pub fn snapshot_catalog(&self, dest: &Path) -> Result<()> {
        anyhow::ensure!(!dest.exists(), "{} esiste già", dest.display());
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

    /// Da tenere mentre si leggono originali fuori da un import (copia di
    /// sicurezza): nessuna eliminazione definitiva li cancella nel mentre.
    pub fn store_read_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.store_gate.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Backup automatico del **solo catalogo** (`library.db`, copiato con
    /// `VACUUM INTO`): mai originali né cache, che restano dove sono. Si fa
    /// se l'ultimo ha più di 24 ore (o non c'è) e il catalogo da allora è
    /// cambiato: una libreria che nessuno tocca non accumula copie. Si salta
    /// se un altro backup è in corso (es. quello prima di un import) o se la
    /// libreria si sta chiudendo. Se ne tengono 3 (`AUTO_BACKUPS_KEPT`).
    /// Gli esiti (errore, quanti falliti di fila) restano nel catalogo, per
    /// l'avviso nell'interfaccia (vedi `auto_backup_warning`). Restituisce il
    /// backup creato.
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
        // Il segno "non cambiato" vale per ciò che c'era prima della copia:
        // quanto scritto nel frattempo resta contato come cambiamento.
        let db = self.db();
        let pre = db.total_changes();
        db.meta_set(META_CHANGED, "0")?;
        db.meta_set(META_AUTO_BACKUP_FAILURES, "0")?;
        db.meta_set(META_AUTO_BACKUP_ERROR, "")?;
        let own = db.total_changes() - pre;
        self.changes_mark.store(before + own, Ordering::SeqCst);
        Ok(Some(made))
    }

    /// Ricorda nel catalogo un backup automatico non riuscito.
    fn note_auto_backup_failure(&self, e: &anyhow::Error) {
        let db = self.db();
        let n: u64 = meta_number(&db, META_AUTO_BACKUP_FAILURES);
        let res = db
            .meta_set(META_AUTO_BACKUP_FAILURES, &(n + 1).to_string())
            .and_then(|_| db.meta_set(META_AUTO_BACKUP_ERROR, &format!("{e:#}")));
        if let Err(err) = res {
            log::warn!("esito del backup automatico non registrato: {err:#}");
        }
    }

    /// Avviso per l'interfaccia: i backup automatici falliscono e non ce n'è
    /// uno riuscito da più di [`AUTO_BACKUP_WARN_AFTER`]. Il messaggio
    /// contiene l'ultimo errore.
    pub fn auto_backup_warning(&self) -> Option<String> {
        let db = self.reader();
        let failures: u64 = meta_number(&db, META_AUTO_BACKUP_FAILURES);
        if failures == 0 {
            return None;
        }
        let error = match db.meta_get(META_AUTO_BACKUP_ERROR) {
            Ok(v) => v.unwrap_or_default(),
            Err(e) => {
                log::warn!("ultimo errore dei backup automatici non letto: {e:#}");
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

    /// Avviso per l'interfaccia se il file system della libreria non sa
    /// bloccare i file (alcuni dischi di rete): due computer potrebbero
    /// aprirla insieme.
    pub fn lock_warning(&self) -> Option<String> {
        self.lock.warning.clone()
    }

    /// Riprova a cancellare gli originali eliminati il cui file non si era
    /// potuto togliere (Windows: file aperto da un altro programma). Un
    /// contenuto che il catalogo conosce (reimportato nel frattempo, o un
    /// backup ripristinato che lo usa ancora) non si tocca mai: si dimentica
    /// solo la richiesta. Se il catalogo non risponde, la richiesta resta e
    /// il file pure. Restituisce i file tolti.
    pub fn retry_pending_deletes(&self) -> usize {
        let pending = match self.db().pending_deletes() {
            Ok(p) => p,
            Err(e) => {
                log::warn!("eliminazioni da riprovare non lette: {e:#}");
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
                    log::warn!(
                        "originale {hash}: catalogo non leggibile, eliminazione rimandata: {e:#}"
                    );
                    continue;
                }
                Ok(BlobDelete::Deleted) => {
                    n += 1;
                    true
                }
                // Di nuovo in uso (il file resta), già sparito o hash non
                // valido (mai un percorso): la richiesta si dimentica.
                Ok(BlobDelete::Referenced | BlobDelete::Missing | BlobDelete::InvalidHash) => true,
                Ok(BlobDelete::Retry) => false,
            };
            if gone {
                if let Err(e) = self.db().remove_pending_delete(&hash) {
                    log::warn!("eliminazione da riprovare non tolta: {e:#}");
                }
            } else {
                left += 1;
            }
        }
        if left > 0 {
            log::warn!("{left} originali eliminati ancora da cancellare: si riproverà");
        }
        n
    }

    /// Segna la libreria come in chiusura (vedi `closed`). Le connessioni
    /// al catalogo restano aperte finché l'istanza vive: per questo un
    /// ripristino aspetta che non ne resti nessuna (vedi `restore_backup`).
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// La libreria è in chiusura o il suo catalogo è stato sostituito.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || catalog_generation(&self.root) != self.generation
    }

    /// Chiude la sessione nel catalogo (le modifiche di questa sessione
    /// contano per il prossimo backup automatico; la sessione risulta chiusa
    /// bene). Va chiamata anche all'uscita dell'app, che può terminare il
    /// processo senza far girare `Drop`. Prima si scrive "catalogo
    /// cambiato": se non riesce, la sessione resta aperta, così la prossima
    /// apertura lo considera cambiato comunque. Niente se il catalogo è
    /// stato sostituito da un ripristino.
    pub fn close_session(&self) {
        if catalog_generation(&self.root) != self.generation
            || self.abandoned.load(Ordering::SeqCst)
        {
            return;
        }
        // File system senza blocchi: il file di blocco si svuota, così la
        // prossima apertura non avvisa di un'altra istanza che non c'è più.
        // Solo se nessun'altra istanza di questo processo è ancora in vita
        // (questa conta finché non è chiusa del tutto).
        if self.lock.live.load(Ordering::SeqCst) <= 1 {
            self.lock.clear_if_unlocked();
        }
        let db = self.db();
        if db.total_changes() > self.changes_mark.load(Ordering::SeqCst) {
            if let Err(e) = db.meta_set(META_CHANGED, "1") {
                log::warn!(
                    "segno di catalogo cambiato non scritto, la sessione resta aperta: {e:#}"
                );
                return;
            }
        }
        if let Err(e) = db.meta_set(META_SESSION, "0") {
            log::warn!("chiusura della sessione non scritta: {e:#}");
        }
        // Il segno appena scritto non conta come cambiamento.
        self.changes_mark
            .store(db.total_changes(), Ordering::SeqCst);
    }

    fn db_path(&self) -> PathBuf {
        self.root.join("library.db")
    }

    /// Backup disponibili, dal più recente: (nome del file, byte).
    pub fn backups(&self) -> Vec<(String, u64)> {
        backups_in(&self.root)
    }

    /// Backup del catalogo della libreria in `root`, senza aprirla (es. un
    /// catalogo che non si apre più): (nome, byte), dal più recente.
    pub fn backups_at(root: &Path) -> Vec<(String, u64)> {
        backups_in(root)
    }

    /// Dati di scatto: per gli elementi importati prima della v2 del catalogo
    /// vengono letti dal file la prima volta che servono, poi ricordati.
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

    /// Da tenere per tutta la scrittura di un blocco di import.
    pub(crate) fn import_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.store_gate.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Accesso esclusivo all'archivio degli originali: nessun blocco di
    /// import è a metà (un file scritto o ritrovato ma non ancora
    /// registrato nel catalogo). Serve per cancellare originali (vedi
    /// [`delete_blob_if_unreferenced`](Self::delete_blob_if_unreferenced)).
    pub(crate) fn store_exclusive(&self) -> RwLockWriteGuard<'_, ()> {
        self.store_gate.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Unico punto in cui si cancella un file da `originals/`. Con
    /// l'archivio in mano in modo esclusivo (`_gate`, vedi
    /// [`store_exclusive`](Self::store_exclusive)) e con la connessione di
    /// scrittura del catalogo tenuta per tutto il tempo, così nessuno può
    /// registrare quel contenuto tra il controllo e la cancellazione: il
    /// file si cancella solo se in quel momento nessuna riga di `blobs` ha
    /// quell'hash e nessun elemento lo usa come originale o come modifica.
    /// Se la cancellazione non riesce (Windows: file aperto) la si registra
    /// per riprovarla alla prossima apertura (vedi
    /// [`retry_pending_deletes`](Self::retry_pending_deletes)). Un errore
    /// del catalogo lascia il file dov'è.
    pub(crate) fn delete_blob_if_unreferenced(
        &self,
        _gate: &RwLockWriteGuard<'_, ()>,
        hash: &str,
    ) -> Result<BlobDelete> {
        // Un hash non valido non diventa mai un percorso da cancellare.
        if !crate::store::is_valid_hash(hash) {
            log::warn!("hash non valido, nessun file cancellato: {hash:?}");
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
                log::warn!("originale {hash} non cancellato, si riproverà: {e}");
                if let Err(e) = db.add_pending_delete(hash) {
                    log::warn!("eliminazione da riprovare non registrata: {e:#}");
                }
                BlobDelete::Retry
            }
        })
    }

    /// Contatore per invalidare le immagini in cache nell'interfaccia.
    pub fn cache_gen(&self) -> Result<i64> {
        self.reader().cache_gen()
    }

    /// Rimette un backup al posto del catalogo. Va chiamato a libreria
    /// chiusa: se in questo processo c'è ancora in vita un'istanza di
    /// `Library` su questa cartella, anche già chiusa con `close` o lasciata
    /// andare con `abandon`, il ripristino si rifiuta (libreria occupata).
    /// Le sue connessioni tengono aperti i file del catalogo: su Windows non
    /// si potrebbero togliere né sostituire. Il catalogo
    /// attuale viene conservato tra i backup ("prima-del-ripristino"; se non
    /// si apre, una sua copia grezza "danneggiato" con WAL e indice). Un
    /// backup fatto da una versione più nuova di PhotoApp, non leggibile o
    /// che non è un catalogo si rifiuta prima di toccare nulla. Il backup si
    /// prepara accanto al catalogo (con il suo WAL, se ne ha uno; date del
    /// cestino, eliminazioni da riprovare, contatori) e solo alla fine prende
    /// il posto di `library.db`: un errore prima di quel punto lascia il
    /// catalogo attuale com'era.
    pub fn restore_backup(root: &Path, name: &str) -> Result<()> {
        let path = root.join("library.db");
        let dir = crate::db::backup_dir(&path);
        // Solo un backup della cartella dei backup, per nome: niente percorsi
        // né altri file.
        if name.contains(['/', '\\']) || !name.starts_with("library-") || !name.ends_with(".db") {
            anyhow::bail!(tr!(InvalidBackup));
        }
        anyhow::ensure!(
            backups_in(root).iter().any(|(n, _)| n == name),
            tr!(BackupNotFound, name = name)
        );
        // Mai sotto un altro processo che ha la libreria aperta (anche su un
        // altro computer, libreria su disco di rete), né sotto un'istanza
        // ancora in vita in questo processo.
        let _lock = LibraryLock::acquire_unshared(root)?;
        let src = dir.join(name);
        // Il backup scelto non si elimina finché il ripristino non è finito:
        // i backup fatti qui sotto ("prima-del-ripristino", "danneggiato")
        // fanno pulizia nella loro famiglia, che può essere la sua.
        let _protected = crate::db::ProtectedBackup::new(&src);

        // Il backup deve essere un catalogo leggibile, e di una versione che
        // questa app sa aprire, prima di toccare nulla.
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
        // Catalogo, WAL e indice attuali copiati da parte insieme, prima che
        // qualunque apertura li tocchi: aprendo (e chiudendo) un catalogo
        // rovinato SQLite può scartare il WAL, e le ultime modifiche possono
        // essere solo lì.
        let aside = AsideCopy::make(root, &dir)?;
        // Il contatore delle cache non deve tornare indietro: le immagini
        // dell'interfaccia sono in cache per id, e gli id del backup possono
        // indicare altri elementi.
        // Anche l'identificativo della libreria resta quello attuale: un
        // backup fatto prima della 0.1.6 non lo ha (ne riceverebbe uno nuovo
        // a caso) e le copie di sicurezza, legate a quello attuale, la
        // rifiuterebbero come un'altra libreria.
        let (old_gen, old_id) = if path.exists() {
            match Db::open_reader(&path) {
                Ok(db) => (
                    db.cache_gen().unwrap_or_else(|e| {
                        log::warn!(
                            "ripristino: contatore delle cache del catalogo attuale non letto, si riparte da 0: {e:#}"
                        );
                        0
                    }),
                    db.library_id()
                        .inspect_err(|e| log::warn!("ripristino: identificativo attuale non letto: {e:#}"))
                        .ok(),
                ),
                Err(e) => {
                    log::warn!("ripristino: catalogo attuale non letto: {e:#}");
                    (0, None)
                }
            }
        } else {
            (0, None)
        };
        // Catalogo attuale illeggibile (spesso il motivo del ripristino):
        // l'identificativo dal backup più recente che lo ha.
        let old_id = old_id.or_else(|| {
            backups_in(root).iter().find_map(|(n, _)| {
                Db::open_reader(&dir.join(n)).ok()?.library_id().ok()
            })
        });
        if old_id.is_none() {
            log::warn!(
                "ripristino: identificativo della libreria non trovato, resta quello del backup: le copie di sicurezza potrebbero non riconoscerla"
            );
        }
        // Il backup, con il suo WAL e il suo indice se ne ha (copia grezza di
        // un catalogo danneggiato), si prepara accanto al catalogo prima di
        // fare altri backup: da qui non dipende più dal file scelto.
        let tmp = root.join(RESTORE_TEMPS[0]);
        if let Err(e) = prepare_restored(&src, &tmp, old_gen, old_id.as_deref()) {
            remove_restore_temps(root);
            return Err(e);
        }
        // Il catalogo attuale finisce tra i backup. Se non si apre o non si
        // copia (rovinato), se ne conserva la copia grezza fatta sopra. Se
        // invece manca lo spazio per il backup, il ripristino si ferma: il
        // catalogo attuale non va sostituito senza averlo messo da parte.
        if path.exists() {
            let saved = Db::open(&path).and_then(|db| {
                db.backup(&path, BACKUP_BEFORE_RESTORE)?;
                Ok(db)
            });
            match saved {
                Ok(db) => {
                    // Tutto il WAL nel file principale prima di toglierlo:
                    // se più avanti WAL e indice si tolgono ma la rinomina
                    // non riesce, il catalogo attuale resta intero. Nessun
                    // altro ha il catalogo aperto (blocco esclusivo), quindi
                    // deve riuscire; se no ci si ferma qui.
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
                    // Catalogo rovinato: il suo WAL (con le ultime modifiche)
                    // resta nella copia grezza, sincronizzata sul disco prima
                    // che WAL e indice si tolgano.
                    log::warn!("catalogo attuale non apribile, ne resta una copia grezza: {e:#}");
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
        // I ritagli dei volti sono per id di volto: quelli del backup possono
        // indicare altri volti. Si rigenerano.
        if let Err(e) = std::fs::remove_dir_all(root.join("cache/faces")) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!("ritagli dei volti non tolti dopo il ripristino: {e}");
            }
        }
        Ok(())
    }

    pub fn db(&self) -> MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Una connessione di sola lettura libera (o la prima, aspettandola).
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

    /// File in cache per un hash: `<cache>/<primi 2>/<hash>.jpg`. Un hash
    /// non valido (catalogo manomesso o rovinato) dà un nome fisso dentro la
    /// cache, mai un percorso altrove.
    fn cache_file(&self, cache: &str, hash: &str) -> PathBuf {
        if !crate::store::is_valid_hash(hash) {
            return self.root.join(cache).join("__").join("hash-non-valido.jpg");
        }
        self.root
            .join(cache)
            .join(&hash[..2])
            .join(format!("{hash}.jpg"))
    }

    pub fn thumb_path(&self, hash: &str) -> PathBuf {
        self.cache_file("cache/thumbs", hash)
    }

    /// Miniatura piccola (lato lungo `thumbs::SMALL_THUMB`): stesso nome della
    /// normale, in un'altra cartella.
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

    /// Codec con cui è salvato un originale (Raw se il catalogo non lo conosce).
    pub fn codec_of(&self, hash: &str) -> Result<Codec> {
        Ok(self.reader().blob_codec(hash)?.unwrap_or(Codec::Raw))
    }

    /// Rende disponibile l'originale come file (senza copia se non è compresso).
    pub fn materialize(&self, hash: &str, ext: &str) -> Result<Materialized> {
        let codec = self.codec_of(hash)?;
        if codec == Codec::Raw {
            return Ok(Materialized {
                path: self.store.path_for(hash),
                _tmp: None,
            });
        }
        let data = self.store.read(hash, codec)?;
        // Estensione dal catalogo (può essere rovinato o manomesso): solo
        // lettere e cifre, mai separatori nel nome del temporaneo.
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

    /// Contenuto da mostrare: la versione modificata se presente, con il suo
    /// tipo e l'orientamento da applicare (le modifiche sono già raddrizzate).
    fn display(a: &AssetDetail) -> (String, String, Kind, Option<u16>) {
        match (&a.edited_hash, &a.edited_ext) {
            // Una modifica di un video (render di Apple Foto) è un video.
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

    /// Contenuto da riprodurre per un video: la versione modificata, se c'è
    /// ed è un video. (hash, estensione).
    pub fn playback(&self, id: i64) -> Result<(String, String)> {
        let a = self.asset(id)?;
        let (hash, ext, kind, _) = Self::display(&a);
        Ok(if kind == Kind::Video {
            (hash, ext)
        } else {
            (a.hash, a.ext)
        })
    }

    /// Percorsi delle miniature di un elemento: quelle "di base" (senza
    /// regolazioni, per hash) e quelle da mostrare (con le regolazioni, se ci
    /// sono, con la loro versione nel nome).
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

    /// Miniatura piccola (lato lungo `thumbs::SMALL_THUMB`): per le celle
    /// piccole della griglia, 4 volte meno pixel.
    pub fn thumbnail_small(&self, id: i64) -> Result<PathBuf> {
        self.thumb_for(id, true)
    }

    /// Percorso della miniatura, generandola se manca. Se la foto ha
    /// regolazioni, la miniatura le riflette.
    pub fn thumbnail(&self, id: i64) -> Result<PathBuf> {
        self.thumb_for(id, false)
    }

    /// Le due miniature (normale e piccola) nascono sempre insieme, dalla
    /// stessa immagine in memoria.
    fn thumb_for(&self, id: i64, small: bool) -> Result<PathBuf> {
        let a = self.asset(id)?;
        let t = self.thumb_set(&a);
        let want = if small { &t.small } else { &t.big };
        if thumbs::usable(want) {
            return Ok(want.clone());
        }
        // Manca solo la piccola (miniature fatte da versioni precedenti):
        // si ricava dalla normale.
        if small {
            if let Some(big) = open_cached_or_drop(&t.big) {
                thumbs::save_small(&big, &t.small)?;
                return Ok(t.small);
            }
        }
        let base = if let Some(base) = open_cached_or_drop(&t.base_big) {
            base
        } else {
            // Un file che non si riesce a decodificare (video rotto, formato
            // senza ffmpeg) non va ritentato a ogni scorrimento: ogni tentativo
            // può tenere occupato un thread fino al timeout dello strumento.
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

    /// Miniature con le regolazioni (dalla miniatura di base già in memoria),
    /// eliminando quelle di versioni precedenti delle regolazioni.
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

    /// Elimina le miniature con regolazioni (`<hash>-<versione>.jpg`) di un
    /// contenuto, tranne quelle in `keep`.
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

    /// Regolazioni automatiche ("bacchetta magica") per un elemento,
    /// calcolate sulla stessa immagine da cui parte l'editor, nella parte che
    /// resta con la geometria `geometry` (rotazione, raddrizzamento,
    /// ritaglio; luce e colore lì dentro non contano). Non salva niente.
    pub fn auto_adjust(&self, id: i64, geometry: Option<&Adjustments>) -> Result<auto::Auto> {
        let a = self.asset(id)?;
        if Self::display(&a).2 == Kind::Video {
            anyhow::bail!(tr!(AutoNotForVideo));
        }
        self.auto_for(&a, geometry)
    }

    fn auto_for(&self, a: &AssetDetail, geometry: Option<&Adjustments>) -> Result<auto::Auto> {
        // La miniatura di base (senza regolazioni) basta per le statistiche ed
        // evita di decodificare di nuovo HEIC e RAW; se manca, l'immagine
        // dell'editor ridotta.
        let img = match open_cached_or_drop(&self.thumb_set(a).base_big) {
            Some(img) => img,
            None => self.render_display(a, AUTO_SIZE)?,
        };
        let visible = match geometry {
            Some(g) => edits::apply(&img, &auto::geometry_only(g)),
            None => img.to_rgb8(),
        };
        Ok(auto::auto(&visible))
    }

    /// Miglioramento automatico di più elementi: per ognuno luce e colore si
    /// calcolano dalla parte visibile della sua foto e sostituiscono quelli
    /// salvati; ritaglio, rotazione e il resto restano. Si saltano video ed
    /// elementi nel cestino; regolazioni salvate illeggibili non si
    /// sovrascrivono. Ogni elemento si salva da sé, e solo se nel frattempo
    /// nessuno ha cambiato le sue regolazioni (es. un ritaglio salvato
    /// dall'editor): in quel caso si rifà con quelle nuove.
    pub fn auto_adjust_many(
        &self,
        ids: &[i64],
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(usize, usize),
    ) -> Result<AutoReport> {
        let mut seen = std::collections::HashSet::new();
        let ids: Vec<i64> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        let total = ids.len();
        let mut rep = AutoReport { total, ..Default::default() };
        for (i, &id) in ids.iter().enumerate() {
            // Anche a libreria chiusa (uscita): niente scritture dopo.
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
                    log::warn!("miglioramento automatico di {id}: {e:#}");
                    if rep.errors.len() < 100 {
                        let name = self.asset(id).map(|a| a.filename).unwrap_or_else(|_| id.to_string());
                        // Solo il messaggio principale: la catena può contenere percorsi interni.
                        rep.errors.push(format!("{name}: {e}"));
                    }
                }
            }
        }
        on_progress(rep.done + rep.skipped + rep.failed, total);
        Ok(rep)
    }

    /// Un elemento di `auto_adjust_many`: vero se migliorato, falso se saltato.
    fn auto_one(&self, id: i64) -> Result<bool> {
        // Regolazioni cambiate durante il calcolo: si rifà, al massimo tre volte,
        // rileggendo anche l'elemento (la sua immagine di base può cambiare).
        for _ in 0..3 {
            let a = self.asset(id)?;
            if Self::display(&a).2 == Kind::Video {
                return Ok(false);
            }
            let Some((saved, ver, trashed)) = self.db().adjustments_state(id)? else {
                anyhow::bail!(tr!(AssetNotFound));
            };
            if trashed {
                return Ok(false);
            }
            let geometry = match saved.as_deref() {
                None => None,
                Some(j) => Some(Adjustments::parse(j).ok_or_else(|| anyhow!(tr!(AdjustmentsUnreadable)))?),
            };
            let found = self.auto_for(&a, geometry.as_ref())?;
            let json = found
                .merge_into(saved.as_deref())
                .ok_or_else(|| anyhow!(tr!(AdjustmentsUnreadable)))?;
            if self.db().set_adjustments_if(id, &json, ver)? {
                return Ok(true);
            }
        }
        anyhow::bail!(tr!(AdjustmentsBusy))
    }

    /// Salva (o toglie, con `None`) le regolazioni di un elemento. Togliendole
    /// si eliminano anche le miniature che le riflettevano.
    pub fn set_adjustments(&self, id: i64, json: Option<&str>) -> Result<()> {
        self.db().set_adjustments(id, json)?;
        if json.is_none() {
            let a = self.asset(id)?;
            let (hash, ..) = Self::display(&a);
            self.remove_adjusted_thumbs(&hash, &[]);
        }
        Ok(())
    }

    /// Immagine da mostrare (versione modificata se c'è) ridotta a lato `max`.
    fn render_display(&self, a: &AssetDetail, max: u32) -> Result<image::DynamicImage> {
        let (hash, ext, kind, orientation) = Self::display(a);
        let m = self.materialize(&hash, &ext)?;
        thumbs::render(&m.path, kind, &ext, orientation, max)
    }

    /// Immagine a piena risoluzione da usare come base per l'export delle
    /// modifiche (i RAW vengono sviluppati dal file originale).
    pub(crate) fn full_image(&self, a: &AssetDetail) -> Result<image::DynamicImage> {
        let (hash, ext, kind, orientation) = Self::display(a);
        let m = self.materialize(&hash, &ext)?;
        if kind == Kind::Raw {
            if let Ok(mut img) = thumbs::develop_raw(&m.path) {
                img.apply_orientation(thumbs::orientation_from_exif(orientation));
                return Ok(img);
            }
        }
        thumbs::render(&m.path, kind, &ext, orientation, u32::MAX)
    }

    /// Anteprima grande per il visualizzatore. `None` se il webview può
    /// mostrare direttamente l'originale (JPEG/PNG/WebP/GIF, video).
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

    /// Conta un'anteprima nuova e ogni tanto riporta la cache entro il limite.
    fn preview_made(&self) {
        if (self.previews_made.fetch_add(1, Ordering::Relaxed) + 1)
            .is_multiple_of(PREVIEW_TRIM_EVERY)
        {
            self.trim_previews(PREVIEW_CACHE_MAX);
        }
    }

    /// Byte da mostrare nel visualizzatore quando il formato è nativo.
    pub fn display_bytes(&self, id: i64) -> Result<(Vec<u8>, String)> {
        let a = self.asset(id)?;
        let (hash, ext, _, _) = Self::display(&a);
        Ok((self.store.read(&hash, self.codec_of(&hash)?)?, ext))
    }

    /// Scrive l'originale di un elemento in un file nuovo, identico bit per
    /// bit (verificato con l'hash del catalogo). Non sovrascrive mai: se il
    /// file esiste già è un errore.
    pub(crate) fn export_blob(&self, a: &AssetDetail, target: &Path) -> Result<()> {
        self.export_content(&a.hash, Codec::parse(&a.codec)?, &a.filename, target)
    }

    /// Come `export_blob`, per un contenuto qualsiasi del catalogo (es. la
    /// versione modificata di un elemento); `name` per i messaggi.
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

    /// Elimina definitivamente: catalogo, originali non più usati, miniature,
    /// anteprime e ritagli dei volti. Restituisce (elementi eliminati, byte
    /// liberati sul disco).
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
            // Prima il catalogo, durevole sul disco, poi i file: un'interruzione
            // (anche di corrente) lascia al massimo file orfani, mai voci del
            // catalogo senza originale.
            db.make_durable(&self.db_path())?;
            purged
        };
        // Copie di lavoro per gli editor esterni (per id).
        for id in &purged.ids {
            let dir = self.edits_dir().join(id.to_string());
            match std::fs::remove_dir_all(&dir) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    log::warn!("{}: copia di lavoro non eliminata: {e}", dir.display())
                }
                _ => {}
            }
        }
        self.forget_faces(&purged.faces);
        let mut bytes = 0;
        for (hash, size) in &purged.freed {
            // Hash non valido: nessun file (vedi `delete_blob_if_unreferenced`).
            if !crate::store::is_valid_hash(hash) {
                log::warn!("hash non valido nel catalogo, nessun file cancellato: {hash:?}");
                continue;
            }
            // Ricontrollo centrale: il file si cancella solo se nessuno lo
            // usa più. Su Windows un file aperto (antivirus, anteprima) non
            // si cancella: resta registrato e si riprova alla prossima
            // apertura, così non restano orfani.
            match self.delete_blob_if_unreferenced(&gate, hash) {
                Ok(BlobDelete::Deleted) => bytes += size,
                Ok(_) => {}
                Err(e) => {
                    log::warn!("originale {hash}: catalogo non leggibile, file tenuto: {e:#}")
                }
            }
            let _ = std::fs::remove_file(self.preview_path(hash));
        }
        // Miniature (normali e piccole, con le versioni delle regolazioni e i
        // segni di errore): una sola lettura per cartella, non una per hash.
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
                    // Nomi: "<hash>.jpg", "<hash>-<versione>.jpg", "<hash>-failed".
                    let stem = n.split(['.', '-']).next().unwrap_or("");
                    if hashes.contains(&stem) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
        Ok((purged.ids.len(), bytes))
    }

    /// Svuota il cestino: tutto, oppure solo gli elementi eliminati da più di
    /// `older_than_secs` secondi (pulizia automatica).
    /// A blocchi: se la libreria si chiude nel frattempo (ripristino, cambio
    /// di libreria) si ferma tra un blocco e l'altro.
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

    /// Originali su disco che il catalogo non conosce più (es. dopo il
    /// ripristino di un backup o un import interrotto). Esclude quelli
    /// scritti negli ultimi 10 minuti, che potrebbero appartenere a un
    /// import ancora in corso.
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

    /// Riporta gli originali orfani nella libreria come nuovi elementi
    /// (date e posizione si rileggono dai file). Restituisce l'esito
    /// dell'import, che è protetto come gli altri (backup e verifica). Gli
    /// orfani di tipo non riconosciuto restano dove sono e sono contati tra
    /// gli errori (`unrecognized`).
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
        // Gli orfani sono già sul disco (adottati al loro posto o
        // collegati): nessun controllo dello spazio, che li conterebbe per
        // intero.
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

    /// Copia un orfano in `dir` con un nome e un'estensione riconoscibili.
    /// Falso se il tipo di file non si riconosce.
    fn materialize_orphan(&self, hash: &str, dir: &Path) -> Result<bool> {
        use std::io::{Read, Write};
        let src = self.store.path_for(hash);
        // Il contenuto potrebbe non corrispondere più al nome (file rovinato):
        // in quel caso si recupera quello che c'è, così com'è.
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
            // Un collegamento (stesso volume: `dir` è nella libreria) non
            // occupa spazio e lascia l'originale al suo posto; l'import lo
            // legge soltanto e trova il contenuto già nell'archivio. Dove i
            // collegamenti non esistono (FAT/exFAT) una copia (su APFS un clone).
            let dest = named(ext);
            if std::fs::hard_link(&src, &dest).is_err() {
                std::fs::copy(&src, &dest)?;
            }
            return Ok(true);
        }
        // Compresso: decodifica in streaming verso un file, mai tutto in memoria.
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

    /// Elimina gli originali orfani e i file temporanei rimasti.
    /// Restituisce (file eliminati, byte liberati).
    pub fn delete_orphans(&self) -> Result<(usize, u64)> {
        let gate = self.store_exclusive();
        let mut n = 0;
        let mut bytes = 0;
        for (hash, size) in self.orphans()? {
            // Ricontrollo centrale sotto il lucchetto: nel frattempo potrebbe
            // essere stato reimportato.
            if self.delete_blob_if_unreferenced(&gate, &hash)? == BlobDelete::Deleted {
                n += 1;
                bytes += size;
            }
        }
        let (tn, tb) = remove_all(self.store.stale_temps(), &|| false);
        Ok((n + tn, bytes + tb))
    }

    /// Rilegge tutti gli originali: quelli che non corrispondono più al loro
    /// hash sono rovinati, quelli che non si riescono a leggere (errore del
    /// disco, file mancante, disco scollegato) sono illeggibili: due cose
    /// diverse. Entrambi vengono segnati nel catalogo (con il tipo), così il
    /// prossimo import dalla sorgente li ricontrolla e li ripara; quelli
    /// integri perdono il segno. Il registro (`logs/verify-…`) si scrive
    /// prima di toccare il catalogo; se poi il catalogo non si aggiorna, il
    /// resoconto si restituisce comunque con `mark_error`. Gli originali
    /// usciti dal catalogo durante la verifica (eliminati, import annullato)
    /// non contano. `cancel` interrompe (si restituisce quanto trovato);
    /// `on_progress(fatti, totale)`.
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
                // Codec sconosciuto (catalogo di una versione più nuova o
                // rovinato): non si sa leggere, il che non dice nulla sul
                // contenuto.
                let r = match Codec::parse(c) {
                    Ok(c) => check_blob(&self.store, h, c),
                    Err(e) => BlobCheck::Unreadable(format!("{e:#}")),
                };
                on_progress(count.fetch_add(1, Ordering::Relaxed) + 1, total);
                Some((h.clone(), r))
            })
            .collect();
        // Interrotta solo se qualcosa è rimasto da controllare.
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
        // Prima il registro: anche se il catalogo non risponde, il resoconto
        // completo resta su disco.
        match self.write_verify_log(&rep) {
            Ok(p) => rep.log_file = Some(p),
            Err(e) => {
                log::warn!("registro della verifica non scritto: {e:#}");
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
                log::warn!("esito della verifica non registrato nel catalogo: {e:#}");
                rep.mark_error = Some(format!("{e:#}"));
            }
        }
        Ok(rep)
    }

    /// Scrive il registro completo di una verifica in
    /// `logs/verify-AAAAMMGG-HHMMSS.txt` (si tengono gli ultimi 50).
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
            // Una riga per file: nomi, hash e messaggi senza a capo né
            // caratteri che travestono il testo (vedi `escape_controls`).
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

    // ---- Volti ----

    fn face_crop_path(&self, face: i64) -> PathBuf {
        self.root
            .join("cache/faces")
            .join(format!("{:02x}", face & 0xff))
            .join(format!("{face}.jpg"))
    }

    /// Analizza le foto non ancora esaminate, a blocchi, finché non finiscono
    /// o `cancel` diventa vero. Il raggruppamento in persone procede insieme:
    /// lo stato (centri delle persone, gruppi in attesa) resta in memoria e
    /// riceve solo i volti nuovi di ogni blocco. Se non c'è nulla da
    /// analizzare non carica nulla. `on_progress(analizzate, totale)`.
    pub fn scan_faces(
        &self,
        models: &FaceModels,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(i64, i64),
    ) -> Result<()> {
        use rayon::prelude::*;
        let version = faces::ANALYSIS_VERSION;
        // Tutto già analizzato: i volti senza persona sono già stati
        // raggruppati alla fine dell'analisi che li ha trovati.
        if self.reader().faces_pending(version, 1)?.is_empty() {
            return Ok(());
        }
        let edits_at_start = self.db().person_edits();
        // Metà dei core: l'app deve restare reattiva.
        let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(1));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("faces-{i}"))
            .build()?;
        // Conteggio una volta sola, poi in memoria.
        let (mut done, mut total) = self.reader().faces_progress(version)?;
        on_progress(done, total);
        // Lo stato dell'analisi precedente, se nel frattempo nessuno ha
        // toccato persone e volti: riconfrontare tra loro tutti i volti senza
        // persona costa quanto il loro numero al quadrato.
        let cached = {
            let mut g = self.face_cluster.lock().unwrap_or_else(|e| e.into_inner());
            // Da qui i volti eliminati si accumulano per questa analisi
            // (vedi `forget_faces`), fino alla fine (anche con un errore).
            *self.forget_pending() = Some(Vec::new());
            g.take().filter(|(e, _)| *e == edits_at_start)
        };
        let _pending = PendingForgetGuard(self);
        // Ricostruito dal catalogo: i volti che contiene (quelli della
        // fotografia letta e quelli aggiunti dall'analisi). Un volto
        // eliminato che non ne fa parte non si toglie: la fotografia lo
        // escludeva già, e toglierlo di nuovo lo sottrarrebbe due volte.
        // `None` con il raggruppamento preso dalla cache (lì ogni
        // eliminazione arriva una volta sola).
        let mut known: Option<std::collections::HashSet<i64>> = None;
        let mut cl = match cached {
            Some((_, cl)) => cl,
            None => {
                let (mut cl, ids) = self.rebuild_clusterer()?;
                known = Some(ids);
                self.apply_clusterer(&mut cl)?;
                // Eliminazioni arrivate mentre si scrivevano le persone nuove.
                self.drain_forgotten(&mut cl, known.as_ref());
                cl
            }
        };
        // Si ferma anche quando la libreria viene chiusa (ripristino, cambio
        // di libreria): l'analisi non deve tenerla occupata.
        while !cancel.load(Ordering::Relaxed) && !self.is_closed() {
            let ids = self.reader().faces_pending(version, FACES_BATCH)?;
            if ids.is_empty() {
                break;
            }
            let results: Vec<(i64, Option<Result<FacesFound>>)> = pool.install(|| {
                ids.par_iter()
                    .map(|&id| {
                        // Annullando, le foto non ancora iniziate si saltano.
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
            // Tutto il blocco in un solo commit (uno per foto costa un
            // fsync ciascuno); ritagli e raggruppamento dopo, senza il catalogo.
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
                                log::warn!("volti: elemento {id} non analizzabile: {err:#}");
                                db.mark_faces_done(id, version)?;
                            }
                        }
                        done += 1;
                    }
                    Ok(())
                })?;
            }
            self.remove_face_crops(&removed);
            // Volti tolti dalla rianalisi: fuori anche dal raggruppamento.
            cl.forget(&removed);
            for (face_ids, crops, found) in saved {
                for ((fid, crop), f) in face_ids.iter().zip(crops).zip(&found) {
                    // Un ritaglio non salvato si rigenera quando serve (vedi
                    // `face_image`): il volto resta nel raggruppamento.
                    if let Err(e) = thumbs::save_jpeg(
                        &image::DynamicImage::ImageRgb8(crop),
                        &self.face_crop_path(*fid),
                        FACE_QUALITY,
                    ) {
                        log::warn!("ritaglio del volto {fid} non salvato: {e:#}");
                    }
                    cl.add(*fid, &f.embedding);
                    if let Some(k) = known.as_mut() {
                        k.insert(*fid);
                    }
                }
            }
            // Foto importate nel frattempo: il totale cresce con loro.
            total = total.max(done);
            on_progress(done, total);
            // Quelli eliminati intanto da altri (eliminazione definitiva,
            // import annullato), dopo aver aggiunto i volti nuovi: uno di
            // loro può essere già stato eliminato. Poi le persone compaiono
            // mentre l'analisi procede.
            self.drain_forgotten(&mut cl, known.as_ref());
            self.apply_clusterer(&mut cl)?;
        }
        // Passata completa solo se nel frattempo l'utente ha cambiato persone
        // o volti (unioni, nomi, correzioni): i centri in memoria non valgono più.
        let edits_now = self.db().person_edits();
        if !cancel.load(Ordering::Relaxed) && edits_now != edits_at_start {
            self.cluster_faces()?;
        } else if edits_now == edits_at_start && cl.memory_bytes() <= FACE_CACHE_MAX_BYTES {
            // Con `face_cluster` in mano: un volto eliminato da qui in poi
            // trova il raggruppamento in cache (vedi `forget_faces`).
            let mut g = self.face_cluster.lock().unwrap_or_else(|e| e.into_inner());
            self.drain_forgotten(&mut cl, known.as_ref());
            *self.forget_pending() = None;
            *g = Some((edits_now, cl));
        }
        self.db().optimize();
        Ok(())
    }

    /// Lo stato del raggruppamento dei volti è tenuto per la prossima analisi.
    #[doc(hidden)]
    pub fn face_cluster_cached(&self) -> bool {
        self.face_cluster
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Volti di una foto, con il ritaglio di ciascuno.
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

    /// Raggruppa in persone i volti che non ne hanno ancora una (passata
    /// completa: centri di tutte le persone e tutti i volti in attesa).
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

    /// Scrive nel catalogo quanto il raggruppamento ha deciso finora e
    /// registra nel raggruppamento le persone appena create.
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

    /// Immagine quadrata di un volto (generata dalla miniatura se manca).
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

    /// Cancella i ritagli in cache di volti eliminati dal catalogo.
    fn remove_face_crops(&self, faces: &[crate::db::RemovedFace]) {
        for f in faces {
            let _ = std::fs::remove_file(self.face_crop_path(f.id));
        }
    }

    /// Volti eliminati dal catalogo (eliminazione definitiva, import
    /// annullato): via i ritagli e fuori dallo stato del raggruppamento tenuto
    /// in memoria, che resta valido per gli altri volti.
    pub(crate) fn forget_faces(&self, faces: &[crate::db::RemovedFace]) {
        if faces.is_empty() {
            return;
        }
        self.remove_face_crops(faces);
        let mut g = self.face_cluster.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, cl)) = g.as_mut() {
            cl.forget(faces);
        } else if let Some(pending) = self.forget_pending().as_mut() {
            // Un'analisi ha il raggruppamento fuori dalla cache: li toglierà
            // lei (vedi `drain_forgotten`).
            pending.extend_from_slice(faces);
        }
    }

    fn forget_pending(&self) -> MutexGuard<'_, Option<Vec<crate::db::RemovedFace>>> {
        self.face_forget_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Toglie dal raggruppamento di un'analisi in corso i volti eliminati
    /// nel frattempo. Con `known` (raggruppamento ricostruito dal catalogo,
    /// vedi `scan_faces`) solo quelli che contiene: gli altri erano già
    /// esclusi dalla fotografia del catalogo.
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

    /// Raggruppamento ricostruito da una fotografia coerente del catalogo
    /// (vedi `Db::face_cluster_snapshot`), con gli id dei volti che contiene.
    /// L'elenco dei volti eliminati è già attivo (`forget_pending`), preso
    /// e svuotato prima della lettura: le eliminazioni arrivate durante la
    /// lettura si applicano qui, solo ai volti della fotografia.
    fn rebuild_clusterer(&self) -> Result<(faces::Clusterer, std::collections::HashSet<i64>)> {
        let snap = self.reader().face_cluster_snapshot()?;
        let mut cl = faces::Clusterer::new(snap.sums, faces::SAME_PERSON, faces::MIN_GROUP);
        for (id, v) in &snap.unassigned {
            cl.add(*id, v);
        }
        self.drain_forgotten(&mut cl, Some(&snap.ids));
        Ok((cl, snap.ids))
    }

    // ---- Manutenzione ----

    /// Tiene la cache delle anteprime sotto `max_bytes`, eliminando le più
    /// vecchie (si rigenerano quando servono). Restituisce i byte liberati.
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
            // Libreria in chiusura: ci si ferma (la cache si rigenera).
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

    /// Elimina i file temporanei lasciati da operazioni interrotte (più
    /// vecchi di un'ora): scritture degli originali, delle cache e dei
    /// backup, cartelle di recupero, catalogo di un ripristino a metà.
    /// Restituisce (file eliminati, byte liberati).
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
            // Libreria in chiusura: niente altre cartelle da percorrere.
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

    /// Toglie le copie di lavoro degli editor esterni non toccate da più di
    /// `max_age`: nessun file della cartella dell'elemento (la copia e i file
    /// di modifiche accanto) è cambiato da allora; aprire la foto nell'editor
    /// dall'app (`edit_copy`) rinnova la data. Si toglie solo la copia di
    /// lavoro stessa, e solo se è ancora identica all'originale (stesso
    /// hash): una copia modificata dall'editor, i file di modifiche e ogni
    /// altro file salvato accanto (es. un'esportazione dell'editor) restano.
    /// Riaprendo la foto la copia si ricrea dall'originale e l'editor
    /// ritrova le sue modifiche. Restituisce (copie eliminate, byte liberati).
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
            // Il più recente tra copia e file di modifiche decide.
            let all_old = files.iter().all(|p| age(p).is_some_and(|a| a > max_age));
            if !all_old || self.is_closed() {
                continue;
            }
            // Cartella di un elemento ancora nel catalogo: solo la sua copia.
            let Some(id) = dir.file_name().to_str().and_then(|n| n.parse::<i64>().ok()) else {
                continue;
            };
            let Ok(a) = self.asset(id) else { continue };
            let copy = self.edit_copy_path(&a);
            if !files.contains(&copy) {
                continue;
            }
            // Controllo e cancellazione uno alla volta, subito di seguito:
            // tra i due l'editor ha meno tempo per modificare la copia.
            match file_hash(&copy) {
                Ok(h) if h == a.hash => {
                    let (dn, dbytes) = remove_all(vec![copy], &|| self.is_closed());
                    n += dn;
                    bytes += dbytes;
                }
                Ok(_) => {}
                Err(e) => log::warn!("{}: copia di lavoro non letta: {e}", copy.display()),
            }
        }
        (n, bytes)
    }

    /// Verifica completa: rilegge tutti gli originali (vedi
    /// [`verify_originals`](Self::verify_originals)) e, con `regenerate`,
    /// rigenera le cache (miniature normali e piccole, anteprime già
    /// presenti, copie di lavoro degli editor esterni). Ogni file è sostituito
    /// al suo posto (scrittura e rinomina atomica), così la griglia non resta
    /// mai senza immagini. Usa metà dei core; `cancel` interrompe (si
    /// restituisce quanto trovato).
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
                    log::warn!("cache dell'elemento {id} non rigenerata: {err:#}");
                }
                let n = count.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_multiple_of(500) {
                    self.trim_previews(PREVIEW_CACHE_MAX);
                }
                on_progress(RebuildPhase::Caches, n, total);
            })
        });
        self.trim_previews(PREVIEW_CACHE_MAX);
        // Le immagini sono state riscritte con gli stessi nomi: l'interfaccia
        // deve rileggerle.
        self.db().bump_cache_gen(0)?;
        Ok(bad)
    }

    /// Rigenera miniature, anteprima (solo se c'era già: le anteprime
    /// nascono quando si apre la foto) e copia di lavoro di un elemento.
    fn regenerate_caches(&self, id: i64) -> Result<()> {
        let a = self.asset(id)?;
        let (hash, ext, kind, _) = Self::display(&a);
        let t = self.thumb_set(&a);
        let preview = self.preview_path(&hash);
        // Una sola decodifica: se serve l'anteprima grande, la miniatura si
        // ricava da lei.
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
        // La copia di lavoro per gli editor esterni non si tocca: se è diversa
        // dall'originale è quasi sempre perché l'editor ci ha salvato sopra, e
        // riscriverla farebbe perdere quel lavoro. Si scrive sempre in modo
        // atomico, quindi non c'è una copia "a metà" da riparare.
        Ok(())
    }

    /// Cartella e percorso della copia di lavoro di un elemento per gli
    /// editor esterni: `edits/<id>/<nome originale>`.
    fn edit_copy_path(&self, a: &AssetDetail) -> PathBuf {
        let name = Path::new(&a.filename)
            .file_name()
            .map(|n| n.to_owned())
            .unwrap_or_else(|| format!("{}.{}", a.id, a.ext).into());
        self.edits_dir().join(a.id.to_string()).join(name)
    }

    /// Copia di lavoro dell'originale per un editor esterno (creata se
    /// manca). Se c'è già, la sua data di modifica si rinnova: la pulizia
    /// delle copie non usate conta da qui. L'originale nella libreria non
    /// viene mai toccato.
    pub fn edit_copy(&self, id: i64) -> Result<PathBuf> {
        let a = self.asset(id)?;
        let dest = self.edit_copy_path(&a);
        if dest.is_file() {
            // Usata adesso: la scadenza delle copie riparte da qui.
            let renewed = std::fs::File::options()
                .write(true)
                .open(&dest)
                .and_then(|f| f.set_modified(std::time::SystemTime::now()));
            if let Err(e) = renewed {
                log::warn!(
                    "{}: data della copia di lavoro non rinnovata: {e}",
                    dest.display()
                );
            }
        } else {
            self.write_edit_copy(&a, &dest)?;
        }
        Ok(dest)
    }

    /// Scrive la copia di lavoro in modo atomico e verificato. Un originale
    /// non compresso si clona (su APFS non occupa spazio finché l'editor non
    /// lo modifica); mai un collegamento al file dell'archivio, che l'editor
    /// potrebbe modificare.
    fn write_edit_copy(&self, a: &AssetDetail, dest: &Path) -> Result<()> {
        let dir = dest.parent().context("edits")?;
        std::fs::create_dir_all(dir)?;
        let codec = Codec::parse(&a.codec)?;
        if codec == Codec::Raw {
            // `std::fs::copy` clona solo verso un file che non esiste ancora.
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
                // Il clone conserva la data dell'originale: la copia nasce adesso.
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
            // Lo svuotamento del buffer può fallire (es. disco pieno): va controllato.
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
        // Non più aperta. Smette di contare tra le istanze in vita solo
        // dopo, quando `lock` si chiude (dopo le connessioni).
        self.closed.store(true, Ordering::SeqCst);
        // Catalogo sostituito da un ripristino: questa connessione è sul
        // file vecchio, non si scrive nulla. Istanza lasciata andare: la
        // sessione è di quella aperta al suo posto.
        if catalog_generation(&self.root) != self.generation
            || self.abandoned.load(Ordering::SeqCst)
        {
            return;
        }
        self.close_session();
        // Statistiche del pianificatore aggiornate alla chiusura.
        self.db().optimize();
    }
}

/// Numero salvato in `meta` (0 se manca o non è un numero; un errore di
/// lettura si registra).
fn meta_number(db: &Db, key: &str) -> u64 {
    match db.meta_get(key) {
        Ok(v) => v.and_then(|v| v.parse().ok()).unwrap_or(0),
        Err(e) => {
            log::warn!("{key}: valore non letto dal catalogo: {e:#}");
            0
        }
    }
}

/// Esito della rilettura di un originale.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BlobCheck {
    Ok,
    Corrupt,
    /// Errore del disco, della memoria o del decodificatore (con il
    /// messaggio): non dice nulla sul contenuto.
    Unreadable(String),
}

/// Esito di [`Library::delete_blob_if_unreferenced`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlobDelete {
    /// File cancellato.
    Deleted,
    /// Il catalogo usa ancora quel contenuto: il file resta.
    Referenced,
    /// Il file non c'era già più.
    Missing,
    /// Non cancellato (es. file aperto su Windows): registrato per
    /// riprovare alla prossima apertura.
    Retry,
    /// Hash non valido: nessun percorso, nessuna cancellazione.
    InvalidHash,
}

/// Rilegge un originale (verifica e controllo di fine import): un errore del
/// disco non è un contenuto rovinato.
pub(crate) fn check_blob(store: &BlobStore, hash: &str, codec: Codec) -> BlobCheck {
    classify_check(store.verify(hash, codec))
}

/// Esito di una rilettura. Rovinato solo se il contenuto non corrisponde
/// all'hash o non è un flusso valido (vedi `store::is_content_error`): ogni
/// altro errore (disco, memoria, creazione del decodificatore, errori
/// interni, o non riconosciuto) lascia l'originale illeggibile, cioè tenuto
/// e da ricontrollare, mai eliminato.
fn classify_check(r: Result<bool>) -> BlobCheck {
    match r {
        Ok(true) => BlobCheck::Ok,
        Ok(false) => BlobCheck::Corrupt,
        Err(e) if !is_io_error(&e) && crate::store::is_content_error(&e) => BlobCheck::Corrupt,
        Err(e) => BlobCheck::Unreadable(format!("{e:#}")),
    }
}

/// Inizio di un hash, per i messaggi.
pub(crate) fn short_hash(h: &str) -> String {
    h.chars().take(12).collect()
}

/// Esito della verifica degli originali.
#[derive(Debug, Clone, Default)]
pub struct VerifyReport {
    /// Originali controllati.
    pub checked: usize,
    /// Hash degli originali il cui contenuto non corrisponde più.
    pub corrupt: Vec<String>,
    /// Hash degli originali che non si sono potuti leggere, con l'errore.
    pub unreadable: Vec<(String, String)>,
    /// Verifica interrotta prima della fine.
    pub cancelled: bool,
    /// Registro completo della verifica, se si è potuto scrivere.
    pub log_file: Option<PathBuf>,
    /// Il catalogo non si è potuto aggiornare con l'esito (i segni dei
    /// rovinati restano quelli di prima): il messaggio d'errore.
    pub mark_error: Option<String>,
    /// Il registro non si è potuto scrivere: il messaggio d'errore.
    pub log_error: Option<String>,
}

/// L'errore viene dal disco (lettura, file mancante, permessi), non dal
/// contenuto: un errore del sistema operativo da qualche parte nella catena.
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

/// Sposta le copie di lavoro degli editor esterni (con i loro file di
/// modifiche) da `cache/edit`, dove stavano fino alla 0.1.4, a `edits/`:
/// la cache deve restare tutta cancellabile. Nulla viene perso: se in
/// `edits/` c'è già un file con lo stesso nome resta il più recente e l'altro
/// si sposta accanto con un suffisso. Ciò che non si può spostare (file
/// aperto in un editor) resta dov'è e si riprova alla prossima apertura.
fn migrate_edit_dir(root: &Path) {
    let old = root.join("cache/edit");
    let Ok(entries) = std::fs::read_dir(&old) else {
        return;
    };
    let new = root.join("edits");
    if std::fs::create_dir_all(&new).is_err() {
        return;
    }
    // Quello che non si sposta resta in `cache/edit`: nessuna pulizia della
    // cache lo tocca (vedi `sweep_temps`), e si riprova alla prossima apertura.
    for e in entries.flatten() {
        let target = new.join(e.file_name());
        match rename_no_replace(&e.path(), &target) {
            Ok(()) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                log::warn!("{}: non spostato in edits/: {err}", e.path().display());
                continue;
            }
        }
        // Cartella già presente: file per file, senza perdere nulla.
        if e.path().is_dir() {
            if let Err(err) = std::fs::create_dir_all(&target) {
                log::warn!("{}: cartella non creata: {err}", target.display());
                continue;
            }
            for f in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
                let t = target.join(f.file_name());
                if let Err(err) = move_keeping_newer(&f.path(), &t) {
                    log::warn!("{}: non spostato in edits/: {err}", f.path().display());
                }
            }
            // Solo se ormai vuota.
            let _ = std::fs::remove_dir(e.path());
        } else {
            log::warn!(
                "{}: in edits/ c'è già un file con lo stesso nome, resta in cache/edit",
                e.path().display()
            );
        }
    }
    // Solo se ormai vuota.
    let _ = std::fs::remove_dir(&old);
}

/// Rinomina `src` in `dest` senza mai sostituire un file o una cartella che
/// c'è già (errore `AlreadyExists`). Su macOS (`renamex_np` con
/// `RENAME_EXCL`) e Linux (`renameat2` con `RENAME_NOREPLACE`) il controllo
/// è atomico; dove il sistema o il file system non lo offrono (Windows,
/// alcuni dischi) si controlla e poi si rinomina: resta un istante in cui un
/// file nuovo con lo stesso nome potrebbe comparire, rischio accettato
/// perché durante la migrazione nessun altro scrive in quelle cartelle.
fn rename_no_replace(src: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
    {
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(src.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(dest.as_os_str().as_bytes())?;
        // SAFETY: due stringhe C valide e terminate da zero per tutta la chiamata.
        #[cfg(target_os = "macos")]
        let r = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        // SAFETY: come sopra; percorsi relativi alla cartella attuale come `rename`.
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
        // Non supportato da questo sistema o file system: si ripiega sotto.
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

/// Sposta `src` in `dest`. Se `dest` esiste già, al suo posto resta il file
/// modificato più di recente e l'altro va accanto con il suffisso
/// `-cache-edit` (o `-cache-edit-2`…): nessuno dei due si perde.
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
        // Quello della cache è più recente: prende il posto, l'altro va accanto.
        rename_no_replace(dest, &side)?;
        rename_no_replace(src, dest)
    } else {
        rename_no_replace(src, &side)
    }
}

/// Prepara in `tmp` il backup `src` da ripristinare, con il suo WAL e il
/// suo indice se li ha (copiati insieme, poi riportati nel catalogo e
/// tolti). Il cestino del backup riparte da adesso (la pulizia automatica
/// dei 30 giorni non deve eliminare subito elementi cestinati tempo prima) e
/// le eliminazioni da riprovare registrate nel backup non valgono più: le
/// due cose insieme, e se non riescono il ripristino non si fa. Il resto
/// (contatore delle cache, segno di catalogo cambiato) si prova un passo
/// alla volta: un errore finisce nel registro. Alla fine il file è
/// sincronizzato sul disco.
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
            log::warn!("ripristino: contatore delle cache non aggiornato: {e:#}");
        }
        if let Err(e) = db.meta_set(META_CHANGED, "1") {
            log::warn!("ripristino: segno di catalogo cambiato non scritto: {e:#}");
        }
        // Tutto nel file principale: WAL e indice non servono più.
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

/// Toglie i file temporanei di un ripristino accanto al catalogo.
fn remove_restore_temps(root: &Path) {
    for t in RESTORE_TEMPS {
        if let Err(e) = std::fs::remove_file(root.join(t)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!("ripristino: {t} non tolto: {e}");
            }
        }
    }
}

/// Mette il catalogo preparato `tmp` al posto di `path`. WAL e indice del
/// catalogo attuale vanno tolti davvero: rimasti accanto al catalogo
/// ripristinato, SQLite riporterebbe le pagine vecchie del WAL nel backup.
/// Prima l'indice (si ricrea dal WAL), poi il WAL: se uno non si toglie
/// (antivirus, indicizzazione su Windows) ci si ferma qui, i temporanei si
/// tolgono e il catalogo attuale resta com'era, con il suo WAL. La
/// generazione avanza solo dopo, e prima della rinomina: nessun istante in
/// cui il catalogo nuovo ha la generazione vecchia. Se la rinomina non
/// riesce il catalogo attuale si riapre normalmente: il suo WAL è già stato
/// riportato nel file principale (vedi `ensure_wal_checkpointed`) o, se il
/// catalogo non si apriva, è conservato nella copia "danneggiato".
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
    // Da qui il catalogo è un altro: le istanze ancora in vita sul vecchio
    // non devono più scriverci (vedi `Drop`).
    bump_catalog_generation(root);
    if let Err(e) = std::fs::rename(tmp, path) {
        remove_restore_temps(root);
        return Err(anyhow::Error::from(e)
            .context(format!("{} -> {}", tmp.display(), path.display()))
            .context(tr!(RestoreNotCompleted)));
    }
    Ok(())
}

/// Il WAL del catalogo in `path` non ha più nulla (manca o è vuoto): tutto
/// è nel file principale, e toglierlo non perde modifiche.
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

/// File temporanei di un ripristino accanto al catalogo (il backup in
/// preparazione e il suo WAL e indice): il primo è quello che prende il
/// posto di `library.db`. Se restano (ripristino interrotto), la pulizia
/// dei temporanei li toglie.
const RESTORE_TEMPS: [&str; 3] = [
    "library.db.restore",
    "library.db.restore-wal",
    "library.db.restore-shm",
];

/// Copie da parte del catalogo attuale (con WAL e indice) fatte all'inizio
/// di un ripristino, nella cartella dei backup. Se non servono (il backup
/// regolare è riuscito) si tolgono al drop.
struct AsideCopy {
    /// (estensione: "", "-wal", "-shm"; copia da parte)
    files: Vec<(&'static str, PathBuf)>,
    /// Cartella dei backup: finché la copia vive, la pulizia dei
    /// temporanei non tocca le copie da parte (vedi `restore_aside_begin`).
    dir: PathBuf,
}

impl AsideCopy {
    fn make(root: &Path, dir: &Path) -> Result<Self> {
        crate::db::restore_aside_begin(dir);
        // Da qui il drop toglie la voce, anche se la copia non riesce.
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
            // Al drop si toglie anche una copia a metà.
            me.files.push((ext, aside.clone()));
            std::fs::copy(&cur, &aside)?;
            // La copia può avere la data del catalogo (macOS, Linux): con
            // quella di adesso nessuna pulizia la prende per un resto vecchio.
            std::fs::File::options()
                .write(true)
                .open(&aside)?
                .set_modified(std::time::SystemTime::now())?;
            crate::store::full_sync_path(&aside)?;
        }
        Ok(me)
    }

    /// Le copie diventano un backup "danneggiato" (nome libero: mai sopra un
    /// altro), sincronizzate sul disco con la cartella. Se qualcosa non
    /// riesce, i file già rinominati si tolgono e l'errore torna.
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
        // Prima WAL e indice, per ultimo il catalogo: un backup "danneggiato"
        // in elenco ha sempre i suoi file accanto.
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
                Err(e) => log::warn!("{}: copia da parte non tolta: {e}", p.display()),
            }
        }
        crate::db::restore_aside_end(&self.dir);
    }
}

/// Etichetta della copia grezza di un catalogo che non si apre (nome dei
/// file su disco: non va cambiata).
const DAMAGED_LABEL: &str = "danneggiato";

/// Blocco di una libreria: `library.lock` con pid e computer del processo
/// che la tiene aperta, bloccato dal sistema operativo finché il processo
/// vive. Se il processo muore (anche senza chiudere) il blocco si libera da
/// solo e la libreria si riprende. Nello stesso processo le aperture
/// condividono lo stesso blocco.
///
/// Sui dischi di rete il blocco vale solo se il protocollo lo inoltra al
/// server (SMB di solito sì; NFS e alcuni NAS non sempre): due computer
/// potrebbero non vedersi. Dove il file system rifiuta del tutto i blocchi
/// la libreria si apre lo stesso, con un avviso nell'interfaccia (vedi
/// `warning`), e si controlla almeno chi ha scritto il file per ultimo.
pub(crate) struct LibraryLock {
    file: Option<std::fs::File>,
    /// File di blocco aperto su un file system che non sa bloccare: si
    /// svuota alla chiusura (vedi `clear_if_unlocked`).
    unlocked: Mutex<Option<std::fs::File>>,
    /// Il file system non sa bloccare i file: avviso per l'interfaccia.
    warning: Option<String>,
    /// Istanze di `Library` su questa cartella ancora in vita, anche se già
    /// chiuse con `Library::close` (le loro connessioni tengono aperto il
    /// catalogo): il ripristino si rifiuta finché ce n'è una. Cresce solo
    /// tenendo `LOCKS` (vedi `acquire_with`), cala quando il [`LiveLock`]
    /// dell'istanza si chiude.
    live: AtomicUsize,
    /// Un ripristino tiene la cartella in modo esclusivo (vedi
    /// [`ExclusiveLock`]): nessuna apertura finché non ha finito.
    restoring: AtomicBool,
    /// Cartella (canonica) a cui vale, come nell'elenco `LOCKS`.
    key: PathBuf,
}

/// Blocco condiviso tenuto da un'istanza di `Library`: finché vive,
/// l'istanza conta in `LibraryLock::live`.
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

/// Blocco tenuto in modo esclusivo da un ripristino: finché vive, ogni
/// apertura della stessa cartella in questo processo è rifiutata
/// (libreria occupata).
pub(crate) struct ExclusiveLock(Arc<LibraryLock>);

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        // Con l'elenco dei blocchi in mano, come chi controlla il segno.
        let _reg = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        self.0.restoring.store(false, Ordering::SeqCst);
    }
}

static LOCKS: Mutex<Vec<(PathBuf, std::sync::Weak<LibraryLock>)>> = Mutex::new(Vec::new());

/// Per quanto si riprova un blocco tenuto da questo stesso processo: è
/// un'istanza appena chiusa che sta ancora rilasciando il file.
const SAME_PROCESS_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Byte letti al massimo dal file di blocco (pid e nome del computer):
/// il file può essere stato scritto da chiunque abbia accesso al disco.
const LOCK_FILE_MAX: u64 = 256;
/// Lunghezza massima del nome del computer mostrato nei messaggi.
const LOCK_HOST_MAX: usize = 64;
/// Cifre massime del pid (un u32 ne ha al più 10).
const LOCK_PID_MAX: usize = 10;

/// Solo caratteri stampabili (niente controlli, separatori di riga
/// Unicode, controlli della direzione né caratteri di larghezza zero), al
/// massimo `max`: il testo finisce in messaggi e nel registro.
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

/// Proprietario scritto nel file di blocco: (pid, computer). Letti al più
/// [`LOCK_FILE_MAX`] byte; pid di sole cifre, nome ripulito e accorciato.
fn lock_owner(path: &Path) -> Option<(String, String)> {
    use std::io::Read;
    // Solo un file normale: una FIFO o un dispositivo al suo posto
    // bloccherebbe la lettura (e un collegamento porterebbe altrove).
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

/// Vedi [`lock_owner`].
fn parse_lock_owner(text: &str) -> Option<(String, String)> {
    let mut lines = text.lines();
    let pid: String = lines.next()?.trim().to_string();
    if pid.is_empty() || pid.len() > LOCK_PID_MAX || !pid.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let host = printable(lines.next().unwrap_or("").trim(), LOCK_HOST_MAX);
    Some((pid, host))
}

/// Il processo `pid` di questo computer è ancora in vita? Nel dubbio sì
/// (su Windows non si controlla).
fn pid_alive(pid: &str) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = pid.parse::<libc::pid_t>() else {
            return true;
        };
        if pid <= 0 {
            return true;
        }
        // SAFETY: il segnale 0 non viene inviato, si controlla solo il pid.
        let r = unsafe { libc::kill(pid, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Apre `library.lock` per scriverci. Non segue i collegamenti simbolici e
/// accetta solo un file normale: in una libreria su un disco condiviso il
/// file potrebbe puntare altrove, e scriverci distruggerebbe il bersaglio
/// (un altro catalogo, un originale).
fn open_lock_file(path: &Path) -> Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK: una FIFO al posto del file non blocca l'apertura.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    // Su Windows il collegamento si riconosce prima di aprirlo.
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

/// Scrive questo processo nel file di blocco (da capo); un errore si
/// registra soltanto: il file serve per i messaggi, il blocco vale lo stesso.
fn write_lock_owner(f: &mut std::fs::File, me: &(String, String)) {
    use std::io::{Seek, Write};
    let res = f
        .set_len(0)
        .and_then(|_| f.seek(std::io::SeekFrom::Start(0)))
        .and_then(|_| write!(f, "{}\n{}\n", me.0, me.1))
        .and_then(|_| f.flush());
    if let Err(e) = res {
        log::warn!("file di blocco della libreria non scritto: {e}");
    }
}

impl LibraryLock {
    /// Blocco della libreria, condiviso con le altre aperture della stessa
    /// cartella in questo processo. L'istanza conta tra quelle in vita
    /// (vedi `live`) da subito, con l'elenco dei blocchi in mano: un
    /// ripristino non può passare tra il blocco e l'apertura del catalogo.
    fn acquire(root: &Path) -> Result<LiveLock> {
        Self::acquire_with(root, true).map(LiveLock)
    }

    /// Come `acquire`, ma rifiuta (libreria occupata) se in questo processo
    /// c'è ancora in vita un'istanza sulla cartella, anche già chiusa (es.
    /// la manutenzione che non ha ancora finito): per il ripristino di un
    /// backup, che non deve trovare connessioni aperte sul catalogo.
    /// Finché il valore restituito vive la cartella resta del ripristino:
    /// le aperture (anche condivise) sono rifiutate.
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
        // Un'istanza di questo processo appena chiusa (riferimento morto
        // ancora nell'elenco): il suo file può essere ancora bloccato per un
        // attimo. Si ricorda tra un tentativo e l'altro.
        let mut recently_ours = false;
        loop {
            let mut reg = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(l) = reg
                .iter()
                .find(|(k, _)| *k == key)
                .and_then(|(_, w)| w.upgrade())
            {
                // Un ripristino in corso esclude tutti; altrimenti si
                // condivide, e un ripristino entra solo se nessuna istanza
                // è ancora in vita.
                let restoring = l.restoring.load(Ordering::SeqCst);
                if !restoring && (share || l.live.load(Ordering::SeqCst) == 0) {
                    if share {
                        l.live.fetch_add(1, Ordering::SeqCst);
                    } else {
                        l.restoring.store(true, Ordering::SeqCst);
                    }
                    return Ok(l);
                }
                // Prima l'elenco, poi il riferimento: se `l` è l'ultimo, il
                // suo drop riprende `LOCKS` (con l'elenco ancora tenuto
                // sarebbe uno stallo).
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
                    // Su Windows il file bloccato non si può leggere: niente dettagli.
                    let owner = lock_owner(&path);
                    let ours = recently_ours || owner.as_ref() == Some(&me);
                    if ours && started.elapsed() < SAME_PROCESS_LOCK_WAIT {
                        // Si aspetta senza tenere l'elenco dei blocchi: le
                        // altre aperture (e chi sta rilasciando) non si fermano.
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
                // File system senza blocchi (alcuni dischi di rete): si apre
                // lo stesso, ma l'interfaccia avvisa. Se il file dice che
                // l'ha aperta per ultimo un altro computer o processo, lo si
                // scrive nell'avviso (potrebbe essere ancora aperta là).
                Err(std::fs::TryLockError::Error(e)) => {
                    log::warn!("blocco della libreria non disponibile: {e}");
                    let w = unlocked_warning(&mut f, &path, &me);
                    // Il file resta aperto per svuotarlo alla chiusura.
                    let l = Self::register(&mut reg, key, None, Some(f), Some(w));
                    l.claim(share);
                    return Ok(l);
                }
            }
        }
    }

    /// Blocco appena registrato (con `LOCKS` in mano): di un'istanza in più
    /// (`share`) o di un ripristino.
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

    /// Senza blocchi del file system: svuota il file di blocco (la libreria
    /// non è più aperta qui). Con il blocco vero non serve: si libera da solo.
    pub(crate) fn clear_if_unlocked(&self) {
        let mut g = self.unlocked.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = g.as_mut() {
            if let Err(e) = f.set_len(0) {
                log::warn!("file di blocco della libreria non svuotato: {e}");
            }
        }
    }
}

/// Avviso per una libreria su un file system senza blocchi; il file di
/// blocco viene comunque riscritto con questo processo. Un processo di
/// questo stesso computer che non è più in vita non conta (chiusura mancata).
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
        // Tutto con l'elenco dei blocchi in mano: una nuova apertura della
        // stessa cartella in questo processo (che scrive il file di blocco
        // tenendo `LOCKS`) non può passare in mezzo, così lo svuotamento
        // non cancella il proprietario appena scritto da lei.
        let mut reg = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        // Solo le voci morte (questa compresa): una nuova apertura della
        // stessa cartella, già registrata, resta.
        let me: *const LibraryLock = self;
        reg.retain(|(_, w)| w.strong_count() > 0 && !std::ptr::eq(w.as_ptr(), me));
        // Tolta la voce, senza blocchi del file system il file si svuota;
        // non se nel frattempo la stessa cartella è stata riaperta (una voce
        // viva con la stessa chiave): il file ora dice chi l'ha aperta.
        if !reg.iter().any(|(k, _)| *k == self.key) {
            self.clear_if_unlocked();
        }
        // Il file si rilascia prima di lasciare `LOCKS`: chi apre di nuovo
        // (e aspetta su `LOCKS`) lo trova già libero.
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

/// Nome di questo computer (per il messaggio di libreria in uso).
fn host_name() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: il buffer è valido per tutta la sua lunghezza.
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

/// Backup del catalogo di una libreria, dal più recente: (nome, byte).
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

/// Vero per i file (o cartelle) più vecchi di un'ora.
fn is_stale(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|a| a.as_secs() > STALE_TEMP_SECS)
}

/// File e cartelle temporanei vecchi in `dir`, fino a `depth` livelli: i
/// nomi dei temporanei di `tempfile` (`.tmp…`, anche le copie di lavoro),
/// dei backup in scrittura (`.library-….tmp`) e delle copie fatte da parte
/// durante un ripristino (`….ripristino.tmp`).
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
            || n.ends_with(crate::db::RESTORE_ASIDE_SUFFIX);
        // Copie da parte di un ripristino in corso in questo processo: servono.
        let restoring = n.ends_with(crate::db::RESTORE_ASIDE_SUFFIX)
            && e.path()
                .parent()
                .is_some_and(crate::db::restore_in_progress);
        if temp && !restoring {
            if e.file_type().is_dir() {
                // Una cartella temporanea si toglie intera: non si scende.
                walk.skip_current_dir();
            }
            if is_stale(e.path()) {
                out.push(e.into_path());
            }
        }
    }
    out
}

/// Elimina file e cartelle: (quanti, byte liberati). Si ferma appena
/// `stop` è vero (libreria in chiusura).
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

/// Hash (blake3, come gli originali) del contenuto di un file.
fn file_hash(p: &Path) -> std::io::Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(std::fs::File::open(p)?)?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// Volti trovati in una foto, con il ritaglio di ciascuno.
type FacesFound = (Vec<faces::Face>, Vec<RgbImage>);

/// Foto analizzate per blocco: abbastanza per tenere occupati i thread,
/// abbastanza poche perché l'annullamento sia rapido.
const FACES_BATCH: usize = 64;

/// Fasi della verifica completa della libreria.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildPhase {
    /// Rilettura degli originali.
    Verify,
    /// Rigenerazione di miniature, anteprime e copie di lavoro.
    Caches,
}

/// Miniature di un elemento (vedi `Library::thumb_set`).
struct ThumbSet {
    hash: String,
    base_big: PathBuf,
    base_small: PathBuf,
    big: PathBuf,
    small: PathBuf,
    adj: Option<Adjustments>,
}

/// Lato dei ritagli dei volti (pixel).
const FACE_CROP: u32 = 192;
const FACE_QUALITY: u8 = 85;

/// Marcatore che la copia di sicurezza (specchio) lascia nella sua cartella.
pub const BACKUP_MARKER: &str = "photoapp-backup.json";
/// Lo stesso marcatore dopo che la copia è stata aperta come libreria.
pub const BACKUP_MARKER_DETACHED: &str = "photoapp-backup.staccato.json";

/// Una copia di sicurezza aperta come libreria diventa una libreria a sé:
/// nuovo identificativo e marcatore messo da parte, così la copia di
/// sicurezza della libreria originale non ci scrive più sopra (troverebbe
/// una cartella senza il suo marcatore e si fermerebbe).
fn detach_backup_mirror(root: &Path, db: &Db) -> Result<()> {
    let marker = root.join(BACKUP_MARKER);
    if !marker.exists() {
        return Ok(());
    }
    let detached = root.join(BACKUP_MARKER_DETACHED);
    // Già staccata in un'apertura precedente (il marcatore non si era potuto
    // rinominare): l'id non cambia di nuovo, si riprova solo la rinomina.
    if !detached.exists() {
        let id = db.reset_library_id()?;
        log::warn!("copia di sicurezza aperta come libreria: staccata (nuovo id {id})");
    }
    // La copia controlla il marcatore della libreria d'origine, non il
    // catalogo: finché il marcatore resta, la libreria d'origine
    // riscriverebbe qui il suo catalogo sopra a questo. Se non si può
    // rinominare (file bloccato da un antivirus o da un programma di
    // sincronizzazione) si scrive accanto il marcatore "staccata", che il
    // motore della copia rispetta comunque. Su un disco di sola lettura non
    // riesce nessuno dei due, ma lì nemmeno la copia può scrivere.
    match std::fs::rename(&marker, &detached) {
        Ok(()) => crate::store::sync_dir(root),
        Err(e) => {
            log::warn!("marcatore della copia non rinominato: {e}");
            if !detached.exists() {
                let res = std::fs::write(&detached, b"{\"detached\":true}\n");
                match res {
                    Ok(()) => crate::store::sync_dir(root),
                    Err(e) => log::warn!("marcatore \"staccata\" non scritto: {e}"),
                }
            }
        }
    }
    Ok(())
}

/// Estensione dai primi byte del contenuto (per recuperare file senza nome).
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
    // Matroska / WebM (EBML): il tipo è scritto nell'intestazione.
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
        // TIFF e molti RAW hanno la stessa intestazione: si distingue dal
        // produttore scritto nei primi KB (il lettore RAW guarda il contenuto).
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
    // MPEG-TS delle videocamere (AVCHD .mts/.m2ts: pacchetti di 192 byte con
    // 4 byte di orario prima del byte di sincronia 0x47; .ts: 188 byte).
    let sync = |start: usize, step: usize| (0..3).all(|k| b.get(start + k * step) == Some(&0x47));
    if sync(4, 192) || sync(0, 188) {
        return Some("mts");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // Nomi che l'app non scrive: restano.
        let other = write("cache/thumbs/ab/IMG-0001.jpg".into());
        let failed = write(format!("cache/thumbs/ab/{h}-failed"));
        drop_unreadable_thumb_derivatives(root);
        assert!(base.exists() && preview.exists() && other.exists() && failed.exists());
        assert!(!adj.exists() && !adj_s.exists() && !base_s.exists() && !face.exists());
        assert!(root.join(THUMB_FIX_MARKER).exists());
        // Dopo il segno non si tocca più nulla.
        let adj2 = write(format!("cache/thumbs/ab/{h}-9876543210.jpg"));
        drop_unreadable_thumb_derivatives(root);
        assert!(adj2.exists());
    }

    /// Una cartella della cache che è un collegamento a una cartella di foto
    /// non va seguita.
    #[cfg(unix)]
    #[test]
    fn thumb_fix_does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        let photos = dir.path().join("foto");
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
        std::fs::write(&p, b"non un jpeg").unwrap();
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
        assert_eq!(sniff_ext(b"testo qualsiasi"), None);
        // Tutte le estensioni riconosciute sono importabili.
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
        std::fs::write(root.join("cache/edit/6/b.pp3"), b"nuovo").unwrap();
        std::fs::write(root.join("edits/6/b.pp3"), b"gia").unwrap();
        std::fs::write(root.join("cache/edit/6/c.xmp"), b"c").unwrap();
        std::fs::write(root.join("edits/6/d.xmp"), b"nuovo in edits").unwrap();
        std::fs::write(root.join("cache/edit/6/d.xmp"), b"vecchio in cache").unwrap();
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
        // Spostamento in background dopo l'apertura.
        assert!(root.join("cache/edit").exists());
        lib.after_open_maintenance();
        let e = lib.edits_dir();
        assert_eq!(std::fs::read(e.join("5/a.jpg.xmp")).unwrap(), b"x");
        assert!(e.join("6/c.xmp").exists());
        // Conflitto: al suo posto il più recente, l'altro accanto con un suffisso.
        assert_eq!(std::fs::read(e.join("6/b.pp3")).unwrap(), b"nuovo");
        assert_eq!(std::fs::read(e.join("6/b-cache-edit.pp3")).unwrap(), b"gia");
        assert_eq!(std::fs::read(e.join("6/d.xmp")).unwrap(), b"nuovo in edits");
        assert_eq!(
            std::fs::read(e.join("6/d-cache-edit.xmp")).unwrap(),
            b"vecchio in cache"
        );
        // Nulla resta nella cache.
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
        rename_no_replace(&d.join("a"), &d.join("nuovo")).unwrap();
        assert_eq!(std::fs::read(d.join("nuovo")).unwrap(), b"a");
        // Un file che non si sposta (in edits/ c'è già una cartella con lo
        // stesso nome) resta in cache/edit, anche dopo la pulizia.
        let root = d.join("L.photoapp");
        std::fs::create_dir_all(root.join("cache/edit")).unwrap();
        std::fs::create_dir_all(root.join("edits/7")).unwrap();
        std::fs::write(root.join("cache/edit/7"), b"resto").unwrap();
        let lib = Library::open(&root).unwrap();
        lib.after_open_maintenance();
        lib.sweep_temps();
        assert_eq!(std::fs::read(root.join("cache/edit/7")).unwrap(), b"resto");
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_that_is_a_link_never_touches_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        std::fs::create_dir_all(&root).unwrap();
        let victim = dir.path().join("vittima.db");
        std::fs::write(&victim, b"contenuto prezioso").unwrap();
        std::os::unix::fs::symlink(&victim, root.join("library.lock")).unwrap();
        let err = Library::open(&root).err().expect("apertura rifiutata");
        assert!(format!("{err:#}").contains("library.lock"), "{err:#}");
        assert_eq!(std::fs::read(&victim).unwrap(), b"contenuto prezioso");
        // Anche una cartella al posto del file si rifiuta.
        std::fs::remove_file(root.join("library.lock")).unwrap();
        std::fs::create_dir(root.join("library.lock")).unwrap();
        assert!(Library::open(&root).is_err());
    }

    #[test]
    fn library_lock_refuses_a_live_owner_and_takes_over_stale_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        std::fs::create_dir_all(&root).unwrap();
        // Blocco lasciato da un processo morto: si riprende.
        std::fs::write(root.join("library.lock"), b"999999\naltro-mac\n").unwrap();
        let lib = Library::open(&root).unwrap();
        // Su Windows il blocco è obbligatorio: il file bloccato non si legge.
        #[cfg(unix)]
        {
            let text = std::fs::read_to_string(root.join("library.lock")).unwrap();
            assert!(
                text.starts_with(&format!("{}\n", std::process::id())),
                "{text}"
            );
        }
        // Nello stesso processo si condivide.
        let again = Library::open(&root).unwrap();
        drop((lib, again));
        // Un altro processo (simulato con un altro handle bloccato) la tiene.
        let other = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join("library.lock"))
            .unwrap();
        other.try_lock().unwrap();
        let err = Library::open(&root).err().expect("libreria in uso");
        assert_eq!(
            crate::error::kind_of(&err),
            Some(crate::error::ErrorKind::Locked)
        );
        // Nemmeno il ripristino di un backup tocca una libreria in uso.
        let backup = Db::open(&root.join("library.db"))
            .unwrap()
            .backup(&root.join("library.db"), "manuale")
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
            parse_lock_owner("123\nmac-di-casa\n"),
            Some(("123".into(), "mac-di-casa".into()))
        );
        // Pid non numerico, vuoto o troppo lungo: nessun proprietario.
        for bad in ["", "\nhost", "12a\nhost", "-1\nhost", "12345678901\nhost"] {
            assert_eq!(parse_lock_owner(bad), None, "{bad:?}");
        }
        // Nome del computer: solo caratteri stampabili, al massimo 64.
        let (_, host) = parse_lock_owner("7\nma\u{1b}[31mc\u{2028}x\u{7}").unwrap();
        assert_eq!(host, "ma[31mcx");
        // Direzione del testo e larghezza zero: tolti.
        let (_, host) = parse_lock_owner("7\nab\u{202e}c\u{200b}d\u{2067}\u{feff}").unwrap();
        assert_eq!(host, "abcd");
        let (_, host) = parse_lock_owner(&format!("7\n{}", "h".repeat(500))).unwrap();
        assert_eq!(host.chars().count(), LOCK_HOST_MAX);
        // File enorme: se ne legge solo l'inizio.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("library.lock");
        std::fs::write(&p, format!("42\n{}", "x".repeat(1 << 20))).unwrap();
        let (pid, host) = lock_owner(&p).unwrap();
        assert_eq!(pid, "42");
        assert!(host.len() <= LOCK_HOST_MAX);
        // Una FIFO al posto del file di blocco: nessuna lettura (che
        // resterebbe bloccata), nessun proprietario.
        #[cfg(unix)]
        {
            let fifo = dir.path().join("fifo.lock");
            let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
            // SAFETY: percorso valido e terminato da zero.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            assert_eq!(lock_owner(&fifo), None);
        }
        // Un processo di questo computer che non esiste più: non in vita.
        assert!(pid_alive(&std::process::id().to_string()));
        #[cfg(unix)]
        assert!(!pid_alive("999999"));
    }

    #[test]
    fn restore_keeps_the_library_id() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        let lib = Library::open(&root).unwrap();
        let path = lib
            .backup_catalog("manuale")
            .unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        drop(lib);
        let id = Db::open_reader(&root.join("library.db")).unwrap().library_id().unwrap();
        // Backup di prima della 0.1.6: senza identificativo.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("DELETE FROM meta WHERE key='library_id'", [])
            .unwrap();
        Library::restore_backup(&root, &name).unwrap();
        let after = Db::open_reader(&root.join("library.db")).unwrap().library_id().unwrap();
        assert_eq!(after, id);
        // Backup con un identificativo diverso (es. di quando la libreria
        // era una copia di sicurezza): vale quello attuale.
        let lib = Library::open(&root).unwrap();
        let path = lib.backup_catalog("manuale").unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        drop(lib);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("UPDATE meta SET value='altro' WHERE key='library_id'", [])
            .unwrap();
        Library::restore_backup(&root, &name).unwrap();
        let after = Db::open_reader(&root.join("library.db")).unwrap().library_id().unwrap();
        assert_eq!(after, id);
    }

    #[test]
    fn restore_refuses_a_library_open_in_this_process() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        let lib = Library::open(&root).unwrap();
        let name = lib
            .backup_catalog("manuale")
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(LibraryLock::acquire_unshared(&root).is_err());
        assert!(Library::restore_backup(&root, &name).is_err());
        assert!(!lib.is_closed(), "l'istanza aperta resta com'era");
        // Chiuse o lasciate andare ma ancora in mano a qualcuno (es. la
        // manutenzione): le loro connessioni tengono aperto il catalogo, che
        // su Windows non si potrebbe sostituire. Il ripristino aspetta.
        let again = Library::open(&root).unwrap();
        lib.close();
        again.abandon();
        let e = Library::restore_backup(&root, &name).unwrap_err();
        assert_eq!(e.to_string(), tr!(LibraryBusy));
        drop(again);
        assert!(
            Library::restore_backup(&root, &name).is_err(),
            "l'altra è ancora in vita"
        );
        drop(lib);
        Library::restore_backup(&root, &name).unwrap();
        // Il backup fatto prima del ripristino contiene tutto il catalogo.
        assert!(!root.join("library.db-wal").exists());
        let lib = Library::open(&root).unwrap();
        assert!(lib
            .backups()
            .iter()
            .any(|(n, _)| n.ends_with("-prima-del-ripristino.db")));
    }

    /// Un'apertura non riuscita dopo il blocco non lascia la cartella
    /// contata come aperta: il ripristino non resta rifiutato.
    #[test]
    // Solo Unix: per far fallire l'apertura il test rinomina il catalogo
    // mentre un'istanza lo tiene aperto, cosa che Windows non permette.
    #[cfg(unix)]
    fn a_failed_open_does_not_keep_the_library_busy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        let name = {
            let lib = Library::open(&root).unwrap();
            lib.backup_catalog("manuale")
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        // Un'istanza in vita tiene il blocco registrato; l'apertura che
        // fallisce (catalogo al posto di una cartella) lo prende e lo lascia.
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

    /// Il WAL si considera riportato solo se manca o è vuoto.
    #[test]
    fn wal_checkpoint_is_checked_before_removing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        let db = Db::open(&path).unwrap();
        db.meta_set("prova", "1").unwrap();
        assert!(
            ensure_wal_checkpointed(&path).is_err(),
            "modifiche ancora solo nel WAL"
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
                        drop(Library::open(&root).expect("mai \"in uso\" da sé stessa"));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        // Le voci morte se ne vanno, quelle vive restano.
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
        // Se "cambiato" non si scrive, la sessione resta aperta.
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

    /// Le copie da parte di un ripristino non hanno la data del catalogo
    /// (vecchia) e, finché il ripristino è in corso, nessuna pulizia le
    /// tocca; dopo, quelle vecchie si tolgono.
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
        assert!(
            age.as_secs() < 600,
            "data di adesso, non quella del catalogo"
        );
        // Anche invecchiata, finché il ripristino è in corso resta.
        std::fs::File::options()
            .write(true)
            .open(&copy)
            .unwrap()
            .set_modified(old)
            .unwrap();
        crate::db::prune_backups(&backups);
        assert!(stale_temps_in(&backups, 1).is_empty());
        assert!(copy.exists());
        // Ripristino finito: la voce se ne va con la copia.
        drop(aside);
        assert!(!copy.exists());
        assert!(!crate::db::restore_in_progress(&backups));
    }

    /// WAL del catalogo attuale che non si toglie: il ripristino si ferma,
    /// il catalogo attuale resta, i temporanei si tolgono e la generazione
    /// non avanza.
    #[test]
    fn restore_stops_when_the_old_wal_cannot_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("library.db");
        std::fs::write(&path, b"attuale").unwrap();
        // Una cartella non vuota al posto del WAL: `remove_file` non riesce.
        std::fs::create_dir_all(root.join("library.db-wal/x")).unwrap();
        let tmp = root.join(RESTORE_TEMPS[0]);
        std::fs::write(&tmp, b"backup").unwrap();
        let before = catalog_generation(&root);
        assert!(install_restored(&root, &tmp, &path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"attuale");
        assert!(!tmp.exists());
        assert_eq!(catalog_generation(&root), before);
        // Tolto l'ostacolo, va a buon fine.
        std::fs::remove_dir_all(root.join("library.db-wal")).unwrap();
        std::fs::write(&tmp, b"backup").unwrap();
        install_restored(&root, &tmp, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"backup");
        assert_eq!(catalog_generation(&root), before + 1);
    }

    /// Un ripristino rifiutato perché la cartella è aperta non si blocca
    /// anche se nel frattempo l'ultima istanza si chiude (il riferimento al
    /// blocco tenuto dal ripristino diventa l'ultimo).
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
                    // Durante un ripristino l'apertura è rifiutata (occupata).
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
            .expect("nessuno stallo sull'elenco dei blocchi");
    }

    /// Un'estensione rovinata nel catalogo non finisce nel nome del
    /// temporaneo di un originale compresso.
    #[test]
    fn materialized_temps_get_a_clean_extension() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("L.photoapp")).unwrap();
        let data = vec![7u8; 64 * 1024];
        let b = lib.store.put_bytes(&data, "tif").unwrap();
        assert_ne!(b.codec, Codec::Raw, "serve un originale compresso");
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

    /// Volti eliminati mentre un'analisi ha il raggruppamento fuori dalla
    /// cache: si accumulano e l'analisi li toglie; senza analisi né cache
    /// non restano da nessuna parte.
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
        // Nessuna analisi in corso, nessuna cache: nulla da accumulare.
        lib.forget_faces(std::slice::from_ref(&gone));
        assert!(lib.forget_pending().is_none());
        // Analisi in corso (raggruppamento preso dalla cache).
        *lib.forget_pending() = Some(Vec::new());
        lib.forget_faces(std::slice::from_ref(&gone));
        assert_eq!(lib.forget_pending().as_ref().map(Vec::len), Some(1));
        let sum: Vec<f32> = a.iter().zip(&b).map(|(x, y)| x + y).collect();
        let mut cl = faces::Clusterer::new(vec![(7, sum)], faces::SAME_PERSON, 9);
        lib.drain_forgotten(&mut cl, None);
        assert_eq!(lib.forget_pending().as_ref().map(Vec::len), Some(0));
        let c = cl.person_center(7).unwrap();
        assert!(c.iter().zip(&a).all(|(x, y)| (x - y).abs() < 1e-5), "{c:?}");
        // Fine dell'analisi: la guardia smette di accumulare.
        drop(PendingForgetGuard(&lib));
        assert!(lib.forget_pending().is_none());
    }

    /// Ripristinare il più vecchio di due backup di una famiglia: il backup
    /// fatto durante il ripristino (prima-del-ripristino, o danneggiato se
    /// il catalogo attuale non si apre) non lo elimina prima che sia
    /// copiato.
    #[test]
    fn restoring_the_oldest_backup_of_a_family_works() {
        for (label, break_current) in [("prima-del-ripristino", false), ("danneggiato", true)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("L.photoapp");
            let lib = Library::open(&root).unwrap();
            let made = lib.backup_catalog("manuale").unwrap();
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
                std::fs::write(root.join("library.db"), b"non un catalogo").unwrap();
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
        mk(d.join("ab/normale.jpg"), true);
        let c = mk(d.join(".library-20240101-000000-x.tmp"), true);
        let mut found = stale_temps_in(d, 2);
        found.sort();
        let mut want = vec![a, b, c];
        want.sort();
        assert_eq!(found, want);
        assert_eq!(remove_all(found, &|| false).0, 3);
    }

    /// Il file di un originale si cancella solo se nessuno lo usa: né una
    /// riga di `blobs`, né un elemento (come originale o come modifica).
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
            // Solo per la prova: una modifica senza riga in `blobs`, per
            // controllare il riferimento da `edited_hash` da solo.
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

    /// Rovinato solo un contenuto che non torna o un flusso non valido;
    /// memoria, creazione del decodificatore, errori interni e ogni errore
    /// non riconosciuto lasciano l'originale illeggibile (tenuto).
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
            io(ErrorKind::OutOfMemory, "memoria"),
            Err(anyhow!("jxl: Cannot create a decoder")),
            Err(anyhow!("errore interno")),
            Err(Error::from_raw_os_error(5).into()),
        ] {
            assert!(
                matches!(classify_check(other), BlobCheck::Unreadable(_)),
                "illeggibile, mai rovinato"
            );
        }
        // Un JPEG XL non valido è rovinato; un flusso zstd troncato anche.
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let h = "d".repeat(64);
        let p = store.path_for(&h);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"non un jxl").unwrap();
        assert_eq!(check_blob(&store, &h, Codec::JxlJpeg), BlobCheck::Corrupt);
        let z = zstd::stream::encode_all(&vec![7u8; 100_000][..], 3).unwrap();
        std::fs::write(&p, &z[..z.len() / 2]).unwrap();
        assert_eq!(check_blob(&store, &h, Codec::Zstd), BlobCheck::Corrupt);
    }

    /// Raggruppamento ricostruito dal catalogo: un volto eliminato che non
    /// è nella fotografia letta (già escluso) non si sottrae di nuovo; uno
    /// che c'è si toglie.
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
        // Tolto solo `b` (volto 4): il centro è quello di `a`.
        let c = cl.person_center(7).unwrap();
        assert!(c.iter().zip(&a).all(|(x, y)| (x - y).abs() < 1e-5), "{c:?}");
        // La ricostruzione dal catalogo applica ciò che è arrivato prima
        // della fine, filtrato: con un catalogo vuoto non resta nulla.
        *lib.forget_pending() = Some(vec![rf(5, &a)]);
        let (_, ids) = lib.rebuild_clusterer().unwrap();
        assert!(ids.is_empty());
        assert_eq!(lib.forget_pending().as_ref().map(Vec::len), Some(0));
        *lib.forget_pending() = None;
    }

    /// Durante un ripristino (blocco tenuto in modo esclusivo) nessuna
    /// apertura della stessa cartella passa; finito, si riapre.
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
            "un ripristino alla volta"
        );
        // Un'istanza chiusa ma ancora in vita tiene aperto il catalogo: il
        // ripristino non entra finché non se ne va.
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

    /// Senza blocchi del file system: il file di blocco non si svuota se la
    /// cartella è già stata riaperta da un'altra voce viva.
    #[test]
    fn a_dropped_lock_never_clears_the_file_of_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.lock");
        std::fs::write(&path, b"123\nquesto\n").unwrap();
        let key = dir.path().join("chiave-di-prova");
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
            "la nuova lo tiene"
        );
        drop(new);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            0,
            "l'ultima lo svuota"
        );
    }

    /// Una chiusura pulita non lascia `-wal` né `-shm`: l'ultima connessione
    /// chiusa è quella di scrittura.
    #[test]
    fn a_clean_close_leaves_no_wal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("L.photoapp");
        let lib = Library::open(&root).unwrap();
        lib.db().meta_set("prova", "1").unwrap();
        let _ = lib.reader().cache_gen().unwrap();
        drop(lib);
        for ext in ["-wal", "-shm"] {
            assert!(
                !root.join(format!("library.db{ext}")).exists(),
                "library.db{ext} rimasto"
            );
        }
    }
}
