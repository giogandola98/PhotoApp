//! Pipeline di import: hash + compressione verificata + metadati + miniatura
//! in parallelo, scrittura nel catalogo a blocchi in transazione.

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

/// File da importare, con eventuali metadati che hanno la precedenza su quelli
/// letti dal file (es. quelli presi dal catalogo di Apple Foto).
#[derive(Debug, Clone, Default)]
pub struct ImportItem {
    pub path: PathBuf,
    pub source: Option<(String, String)>, // (sorgente, id nella sorgente)
    pub filename: Option<String>,
    /// Data di scatto (ora locale "ingenua") che prevale sull'EXIF.
    pub taken_at: Option<i64>,
    /// Data da usare solo se il file non ne ha una propria (EXIF/video).
    pub fallback_taken_at: Option<i64>,
    pub tz_offset: Option<i32>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub favorite: bool,
    pub hidden: bool,
    pub title: Option<String>,
    pub caption: Option<String>,
    /// La sorgente sa già che è uno screenshot (Apple Foto).
    pub screenshot: bool,
    /// Dimensione del file, se già letta preparando l'elenco (evita una
    /// seconda lettura dei metadati nel controllo dello spazio).
    pub size: Option<u64>,
}

/// Opzioni di un import.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImportOptions {
    /// Salta il controllo dello spazio libero (l'utente ha scelto "Importa
    /// comunque": la stima conta anche doppioni e non vede lo spazio
    /// liberabile di APFS; oppure recupero degli orfani, già sul disco).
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
    /// Elementi eliminati definitivamente in passato, quindi non reimportati.
    pub skipped: usize,
    /// Elementi già in libreria ma nel cestino, riportati nella libreria
    /// dall'import (altrimenti la pulizia del cestino li eliminerebbe).
    pub restored: usize,
    /// Recupero degli orfani: file di tipo non riconosciuto, lasciati dove
    /// sono (contati anche in `failed`).
    pub unrecognized: usize,
    /// Originali già in libreria ma mancanti o rovinati sul disco, riscritti
    /// dalla sorgente di questo import.
    pub repaired: usize,
    /// Cartelle che non si sono potute leggere (permessi, disco): quanti.
    pub unreadable: usize,
    /// I loro messaggi (i primi), per l'interfaccia.
    pub unreadable_dirs: Vec<String>,
    pub bytes_in: u64,
    pub bytes_stored: u64,
    pub current: String,
    /// I primi errori (quelli mostrati nell'interfaccia durante l'import).
    pub errors: Vec<String>,
    /// Tutti gli errori, per il file di registro.
    #[serde(skip)]
    pub all_errors: Vec<String>,
    /// File di registro scritto a fine import, se ci sono stati errori.
    pub log_file: Option<String>,
    /// L'import è stato interrotto dall'utente (quanto già fatto resta).
    pub cancelled: bool,
    /// Nomi dei file che, riletti dopo l'import, non corrispondono a quanto
    /// importato. Se non è vuoto il backup "prima-dell-import" viene tenuto.
    pub unverified: Vec<String>,
    /// Avvisi sull'import nel suo insieme, non su un file (backup non fatto,
    /// catalogo non reso durevole, registro non scritto…): l'interfaccia li
    /// mostra sempre. Finiscono anche nel registro.
    pub warnings: Vec<String>,
    /// Originali scritti da questo import: sono gli unici da ricontrollare
    /// alla fine.
    #[serde(skip)]
    pub written: Vec<Written>,
}

impl Progress {
    /// Conta un elemento non riuscito e ne registra il messaggio.
    pub fn fail(&mut self, msg: String) {
        self.failed += 1;
        self.error(msg);
    }

    /// Registra un messaggio d'errore (tutti nel registro, i primi anche
    /// nell'interfaccia).
    pub(crate) fn error(&mut self, msg: String) {
        if self.errors.len() < 200 {
            self.errors.push(msg.clone());
        }
        self.log_only(msg);
    }

    /// Messaggio solo per il registro (es. cartelle non leggibili, che
    /// l'interfaccia mostra a parte e non sono file non importati).
    pub(crate) fn log_only(&mut self, msg: String) {
        if self.all_errors.len() < 100_000 {
            self.all_errors.push(msg);
        }
    }

    /// Avviso sull'import nel suo insieme (vedi `warnings`), anche nel registro.
    pub(crate) fn warn(&mut self, msg: String) {
        log::warn!("import: {msg}");
        if self.warnings.len() < 50 {
            self.warnings.push(msg.clone());
        }
        self.log_only(msg);
    }
}

/// Un originale scritto da un import, con quanto serve per ricontrollarlo
/// e, se non torna, riscriverlo dalla sorgente o annullarne l'import.
#[derive(Debug, Clone)]
pub struct Written {
    pub hash: String,
    pub codec: crate::store::Codec,
    /// File da cui è stato importato.
    pub source: PathBuf,
    pub ext: String,
    /// Copiato in streaming (video, file grandi).
    pub streaming: bool,
    /// L'elemento è nato con questo import (non era già nel catalogo).
    pub new_asset: bool,
    pub orig_size: u64,
    pub stored_size: u64,
}

/// Etichetta del backup del catalogo fatto prima di un import (nome dei
/// file su disco: non va cambiata). Non si fa per un catalogo vuoto né per
/// un import piccolo dopo un backup automatico recente (vedi
/// [`ImportGuard::begin`]).
pub const BACKUP_BEFORE_IMPORT: &str = "prima-dell-import";

/// Import piccoli (file) per cui basta il backup automatico recente.
pub const SMALL_IMPORT: usize = 20;

/// Import come transazione sicura: prima un backup del catalogo, alla fine
/// la rilettura degli originali scritti. Se tutto torna il backup si
/// elimina; altrimenti resta (con i nomi dei file da controllare). Se
/// l'import si interrompe con un errore la rilettura si fa lo stesso
/// (vedi [`finish_failed`](Self::finish_failed)) e il backup resta.
/// "Resta" vale finché la pulizia dei backup lo permette: di questo tipo si
/// tengono solo i 2 più recenti (`db::BACKUPS_KEPT_PER_LABEL`). Il backup
/// può non esserci affatto: catalogo vuoto, import piccolo dopo un backup
/// automatico recente, spazio insufficiente con "Importa comunque" (vedi
/// [`begin`](Self::begin)).
pub struct ImportGuard {
    backup: Backup,
    /// Id più alto già assegnato all'inizio dell'import: gli elementi con id
    /// maggiore sono nati con questo import (vedi `Db::forget_failed_import`).
    start_id: i64,
}

/// Backup del catalogo prima dell'import: fatto, o perché no.
enum Backup {
    Made(PathBuf),
    /// Catalogo vuoto: niente da proteggere.
    EmptyCatalog,
    /// Import piccolo con un backup automatico recente.
    RecentAuto,
    /// Spazio insufficiente e l'utente ha scelto "Importa comunque".
    NoSpace,
}

impl ImportGuard {
    /// `items`: quanti file si stanno per importare. Un catalogo vuoto non
    /// ha nulla da proteggere: nessun backup. Per un import piccolo (fino a
    /// [`SMALL_IMPORT`]) con un backup automatico delle ultime 24 ore e un
    /// catalogo non cambiato da allora, la copia del catalogo (che su
    /// librerie grandi costa secondi) si salta: il backup automatico vale
    /// come copia di prima dell'import. Come [`begin_with`](Self::begin_with)
    /// con le opzioni predefinite e senza avanzamento.
    pub fn begin(lib: &Library, items: usize) -> Result<Self> {
        Self::begin_with(
            lib,
            items,
            ImportOptions::default(),
            &mut Progress::default(),
            &mut |_| {},
        )
    }

    /// Come [`begin`](Self::begin). Durante la copia (che può anche
    /// aspettare un backup automatico in corso) la fase dell'avanzamento è
    /// "Backup del catalogo". Se per la copia manca lo spazio l'errore ha il
    /// tipo `NoSpace` (l'interfaccia offre "Importa comunque"); con
    /// `skip_space_check` l'import continua senza backup, con un avviso.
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
            // Connessione propria (le letture dell'interfaccia non aspettano
            // la copia), un backup alla volta.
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

    /// Messaggio per un originale che non torna, secondo se il backup di
    /// prima dell'import c'è (e se no, perché).
    fn verify_failed(&self, name: &str) -> String {
        match self.backup {
            Backup::Made(_) => tr!(ImportVerifyFailed, name = name),
            Backup::RecentAuto => tr!(ImportVerifyFailedNoBackup, name = name),
            Backup::EmptyCatalog => tr!(ImportVerifyFailedEmptyCatalog, name = name),
            Backup::NoSpace => tr!(ImportVerifyFailedNoSpace, name = name),
        }
    }

    /// Come [`finish`](Self::finish) dopo un import interrotto da un errore:
    /// gli originali già scritti si ricontrollano lo stesso, e il backup di
    /// prima dell'import resta comunque.
    pub fn finish_failed(
        self,
        lib: &Library,
        p: &mut Progress,
        on_progress: &mut dyn FnMut(&Progress),
    ) {
        self.finish_inner(lib, p, on_progress, true);
    }

    /// Ricontrolla gli originali scritti. Un errore del disco nella
    /// rilettura non è un contenuto rovinato: il file resta, segnato come
    /// illeggibile. Uno che non torna si riscrive dal file sorgente; se non
    /// si può (sorgente sparita o cambiata) e l'elemento è nato con questo
    /// import, l'elemento viene tolto dal catalogo e poi il file rovinato si
    /// elimina (o, se non si riesce, si riprova alla prossima apertura): il
    /// file risulta tra i non riusciti e un nuovo import lo riprova. Il file
    /// di un elemento che c'era già non si elimina mai: resta segnato
    /// rovinato. Il catalogo viene reso durevole sul disco (se non riesce,
    /// lo si dice nell'avanzamento); se tutto torna il backup si elimina,
    /// altrimenti resta.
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
        // Si verifica con il codec che il catalogo registra per quell'hash
        // (un altro elemento dello stesso blocco può aver salvato lo stesso
        // contenuto con un altro codec). Un originale non più nel catalogo
        // (eliminato definitivamente nel frattempo) non si controlla.
        let bad: Vec<(&Written, BlobCheck)> = written
            .par_iter()
            .filter_map(|w| match catalog_check(lib, &w.hash) {
                Some(c) if c != BlobCheck::Ok => Some((w, c)),
                _ => None,
            })
            .collect();
        let mut unverified = Vec::new();
        let now = chrono::Utc::now().timestamp();
        // Un segno non registrato si dice nell'avanzamento: la prossima
        // verifica lo ritroverà, ma l'utente deve saperlo subito.
        let mark = |p: &mut Progress, hash: &str, name: &str, kind: Damage| {
            if let Err(e) = lib
                .db()
                .record_verify(&[(hash.to_string(), kind)], &[], now)
            {
                log::warn!("originale {hash}: segno di danno non registrato: {e:#}");
                p.warn(tr!(ImportMarkFailed, name = name, error = format!("{e:#}")));
            }
        };
        for (w, check) in bad {
            let name = lib
                .reader()
                .name_for_hash(&w.hash)
                .unwrap_or_else(|_| short_hash(&w.hash));
            // Nessun purge mentre si riscrive il file (l'eliminazione prende
            // poi l'archivio in modo esclusivo, vedi `remove_forgotten_blob`).
            let gate = lib.import_guard();
            if let BlobCheck::Unreadable(err) = &check {
                log::warn!("{name}: originale non rileggibile a fine import (tenuto): {err}");
                mark(p, &w.hash, &name, Damage::Unreadable);
                p.error(tr!(ImportVerifyUnreadable, name = name));
                unverified.push(name);
                continue;
            }
            let why = match heal(lib, w) {
                Heal::Done => {
                    log::warn!(
                        "{name}: originale rovinato alla rilettura, riscritto dalla sorgente"
                    );
                    continue;
                }
                Heal::Kept(why) => {
                    // Il file riscritto c'è: non si elimina. Il catalogo
                    // potrebbe non saperlo; la prossima verifica lo dirà.
                    log::warn!("{name}: originale riscritto ma non registrato: {why}");
                    mark(p, &w.hash, &name, Damage::Corrupt);
                    p.error(self.verify_failed(&name));
                    unverified.push(name);
                    continue;
                }
                Heal::Failed(why) => why,
            };
            log::warn!(
                "{name}: originale {} rovinato e non riscritto dalla sorgente: {why}",
                w.hash
            );
            let msg = if w.new_asset {
                // Il risultato si prende prima del match: il lucchetto del
                // catalogo non deve restare preso mentre si registra
                // l'eliminazione da riprovare.
                let forgotten = lib.db().forget_failed_import(&w.hash, self.start_id);
                match forgotten {
                    Ok(faces) => {
                        lib.forget_faces(&faces);
                        // Prima il catalogo senza l'elemento, durevole sul
                        // disco, poi il file: un'interruzione non lascia mai
                        // una voce del catalogo senza originale.
                        // Anche qui il risultato prima del match: il lucchetto
                        // del catalogo non resta preso durante l'eliminazione.
                        let durable = lib.db().make_durable(&lib.root.join("library.db"));
                        match durable {
                            Ok(()) => {
                                // Contenuto ancora usato da un elemento che
                                // c'era già: il file resta. Si segna solo se
                                // riletto ora è ancora rovinato (un altro
                                // import può averlo riscritto integro).
                                if remove_forgotten_blob(lib, gate, &w.hash)
                                    && catalog_check(lib, &w.hash)
                                        .is_some_and(|c| c != BlobCheck::Ok)
                                {
                                    mark(p, &w.hash, &name, Damage::Corrupt);
                                }
                            }
                            Err(e) => {
                                log::warn!(
                                    "{name}: catalogo non reso durevole, il file resta (orfano): {e:#}"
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
                        // Ancora nel catalogo: il file resta, segnato.
                        log::warn!("{name}: elemento non tolto dal catalogo: {e:#}");
                        mark(p, &w.hash, &name, Damage::Corrupt);
                        self.verify_failed(&name)
                    }
                }
            } else {
                // Originale di un elemento che c'era già: mai cancellato.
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
                        "{}: backup di prima dell'import non eliminato: {e}",
                        b.display()
                    ),
                }
            }
        }
        p.unverified = unverified;
    }
}

/// Originale già importato come lo descrive il catalogo. Una riga che non si
/// legge (codec sconosciuto, scritto da una versione più nuova o rovinato)
/// non deve fermare l'intero import: l'elemento si tratta come da
/// riscrivere, cosa sempre sicura (la riscrittura è verificata).
fn known_or_reprocess(db: &crate::db::Db, hash: &str) -> Option<crate::store::KnownBlob> {
    db.blob_known(hash).unwrap_or_else(|e| {
        log::warn!("originale {hash}: riga del catalogo non leggibile, si riscrive: {e:#}");
        None
    })
}

/// Rilegge un originale con il codec registrato nel catalogo per il suo
/// hash. `None` se il catalogo non lo conosce più (eliminato) o non si
/// legge: niente da controllare né da segnare.
fn catalog_check(lib: &Library, hash: &str) -> Option<BlobCheck> {
    let known = match lib.reader().blob_known(hash) {
        Ok(k) => k?,
        Err(e) => {
            log::warn!("originale {hash}: catalogo non leggibile, controllo saltato: {e:#}");
            return None;
        }
    };
    Some(check_blob(&lib.store, hash, known.codec))
}

/// Cancella il file di un originale appena tolto dal catalogo, solo se
/// nessuno lo usa più (vedi `Library::delete_blob_if_unreferenced`); se non
/// si riesce (Windows: file aperto) lo si ricorda per la prossima apertura.
/// Lascia la guardia condivisa dell'import (`shared`) e prende l'archivio in
/// modo esclusivo: un altro import a metà di un blocco potrebbe aver appena
/// ritrovato questo file senza averlo ancora registrato. Vero se il file
/// resta perché il catalogo lo usa ancora (o non si è potuto leggere).
fn remove_forgotten_blob(
    lib: &Library,
    shared: std::sync::RwLockReadGuard<'_, ()>,
    hash: &str,
) -> bool {
    drop(shared);
    let gate = lib.store_exclusive();
    match lib.delete_blob_if_unreferenced(&gate, hash) {
        Ok(BlobDelete::Referenced) => {
            log::warn!("originale {hash}: ancora usato da un elemento, il file resta");
            true
        }
        Ok(_) => false,
        Err(e) => {
            log::warn!("originale {hash}: catalogo non leggibile, il file resta: {e:#}");
            true
        }
    }
}

/// Esito della riscrittura di un originale dalla sorgente.
enum Heal {
    /// Riscritto, riletto e registrato.
    Done,
    /// Il file su disco non va eliminato (riscritto ma non registrato o non
    /// reso durevole, oppure non rileggibile per un errore del disco).
    Kept(String),
    /// La sorgente non ha più quel contenuto o non si legge: niente da
    /// fare. Con il motivo, per il registro e per il messaggio all'utente.
    Failed(String),
}

/// Riscrive dalla sorgente un originale che non ha superato la verifica.
fn heal(lib: &Library, w: &Written) -> Heal {
    let b = match lib
        .store
        .rewrite_from(&w.source, &w.ext, &w.hash, w.streaming)
    {
        Ok(Some(b)) => b,
        Ok(None) => return Heal::Failed(tr!(SourceChanged).into()),
        Err(e) => {
            log::warn!(
                "originale {}: riscrittura dalla sorgente non riuscita: {e:#}",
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

/// Scrive l'elenco completo degli errori in `logs/import-<data>.txt` nella
/// libreria. Restituisce il percorso, o `None` se non ci sono errori o se il
/// registro non si è potuto scrivere (lo dice un avviso nell'avanzamento).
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
    // Una riga per errore: nomi di file e messaggi senza a capo né
    // caratteri che travestono il testo (vedi `escape_controls`).
    for e in &p.all_errors {
        text.push_str(&crate::logging::escape_controls(e));
        text.push('\n');
    }
    crate::logging::write_private(&path, text.as_bytes())?;
    // Si tengono gli ultimi 50 registri.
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

/// Stato di un elemento prima dell'import.
enum Slot {
    New,
    Known(i64),
    Deleted,
}

/// Esito per ogni elemento: id dell'asset (nuovo o già esistente).
pub type ImportResult = Vec<Option<i64>>;

/// Sopra questa soglia il file è copiato in streaming invece che letto in memoria.
const STREAM_THRESHOLD: u64 = 256 * 1024 * 1024;
const CHUNK: usize = 48;

/// Memoria massima occupata insieme dai file letti per intero durante l'import.
const MEMORY_BUDGET: u64 = 1536 * 1024 * 1024;

/// Prenotazione di memoria: aspetta finché c'è posto nel budget comune.
/// Un file più grande del budget passa comunque, ma da solo.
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
    /// Data di scatto e fuso letti dai metadati del file (senza ripieghi),
    /// per l'abbinamento delle Live Photo.
    meta_time: ShotTime,
}

/// Data di scatto (ora locale) e fuso (secondi rispetto a UTC) letti dai
/// metadati di un file.
type ShotTime = (Option<i64>, Option<i32>);

fn process(lib: &Library, item: &ImportItem) -> Result<Processed> {
    let path = &item.path;
    let kind = meta::classify(path).ok_or_else(|| anyhow::anyhow!(tr!(UnsupportedFormat)))?;
    let ext = meta::normalized_ext(path).unwrap_or_default();
    let size = std::fs::metadata(path)?.len();

    // Contenuto già in libreria (es. la stessa foto da un'altra sorgente): il
    // codec si legge dal catalogo invece di decodificare il blob.
    let known = |h: &str| lib.reader().blob_known(h).ok().flatten();
    let streaming = kind == Kind::Video || size > STREAM_THRESHOLD;
    let blob = if streaming {
        lib.store.put_file_streaming_known(path, &known)?
    } else {
        // Il file intero più i buffer di compressione: con molti file grandi
        // (TIFF, PSD) in parallelo la memoria va contingentata.
        let _budget = MemoryBudget::acquire(size.saturating_mul(3));
        let data = std::fs::read(path)?;
        lib.store.put_bytes_known(&data, &ext, &known)?
    };

    // Un file strano non deve far fallire l'import per un panico nel
    // lettore dei metadati o nel decodificatore della miniatura.
    let m = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| meta::read(path, kind)))
        .unwrap_or_default();
    let mtime = std::fs::metadata(path)
        .and_then(|md| md.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        // Il catalogo usa l'ora locale "ingenua" (come l'EXIF): converte.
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

    // Miniature subito (normale e piccola insieme), dal file sorgente: evita
    // una decompressione dopo. L'orientamento è già noto: l'EXIF non si rilegge.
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
                log::warn!("miniatura {}: {e}", path.display());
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

/// Importa una lista di file. `on_progress` è chiamata dopo ogni blocco.
pub fn import_items(
    lib: &Library,
    items: &[ImportItem],
    cancel: &AtomicBool,
    progress: &mut Progress,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<ImportResult> {
    Ok(import_items_dated(lib, items, cancel, progress, on_progress)?.0)
}

/// Come [`import_items`], con in più la data di scatto letta dai metadati
/// di ogni file elaborato (`None` per quelli non letti: già presenti,
/// saltati, non riusciti).
fn import_items_dated(
    lib: &Library,
    items: &[ImportItem],
    cancel: &AtomicBool,
    progress: &mut Progress,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<(ImportResult, Vec<Option<ShotTime>>)> {
    let mut out: ImportResult = vec![None; items.len()];
    let mut dates: Vec<Option<ShotTime>> = vec![None; items.len()];
    // Si somma: il recupero degli orfani arriva con quelli già scartati.
    progress.total += items.len();
    let now = chrono::Utc::now().timestamp();

    let mut written = std::collections::HashSet::new();
    let mut repaired = std::collections::HashSet::new();
    for (chunk_idx, chunk) in items.chunks(CHUNK).enumerate() {
        if cancel.load(Ordering::Relaxed) {
            progress.cancelled = true;
            break;
        }
        // Nessun purge finché il blocco non è scritto nel catalogo: un
        // originale già presente potrebbe sparire tra la scrittura e il commit.
        let _gate = lib.import_guard();
        // Salta ciò che è già stato importato dalla stessa sorgente (import
        // ripetibile) e ciò che l'utente ha eliminato definitivamente. Dal
        // catalogo si legge tutto in una volta; i file si controllano dopo,
        // senza tenere la connessione di scrittura (su un disco lento o di
        // rete ogni controllo può costare).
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
                // Già importato, ma il suo originale non c'è più sul disco
                // (cancellato, ripristino di un backup): si riprende dalla
                // sorgente. Lo stesso se è stato trovato rovinato da una
                // verifica o la sua dimensione non torna: si rilegge la
                // sorgente e, se serve, si ripara (vedi `BlobStore::existing`).
                Seen::Imported(a, h, known) => {
                    if blob_looks_intact(lib, &h, known.as_ref()) {
                        Slot::Known(a)
                    } else {
                        Slot::New
                    }
                }
            })
            .collect();

        // Annullando, gli elementi non ancora iniziati si saltano; quelli già
        // elaborati vengono comunque scritti nel catalogo qui sotto.
        let results: Vec<Option<Result<Processed>>> = chunk
            .par_iter()
            .zip(state.par_iter())
            .map(|(it, st)| {
                (matches!(st, Slot::New) && !cancel.load(Ordering::Relaxed)).then(|| {
                    // Un panico su un file (decodificatore, libreria esterna)
                    // è un errore di quel file, non dell'import.
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| process(lib, it)))
                        .unwrap_or_else(|_| Err(anyhow!(tr!(InternalError))))
                })
            })
            .collect();

        // Gli originali scritti devono essere al sicuro sul disco prima che
        // il catalogo li registri.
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
        // Tutto il blocco in una transazione: se qualcosa fallisce si annulla
        // e la connessione condivisa resta utilizzabile. I conteggi del blocco
        // si raccolgono a parte e passano all'avanzamento solo se il blocco è
        // confermato: dopo un annullamento la verifica di fine import non
        // deve rileggere, riparare o dimenticare righe che non esistono.
        let tally = db.atomic(|| -> Result<ChunkTally> {
            let mut t = ChunkTally::default();
            for (i, ((it, st), res)) in chunk.iter().zip(state).zip(results).enumerate() {
                let idx = chunk_idx * CHUNK + i;
                if matches!(st, Slot::New) && res.is_none() {
                    // Annullato prima di iniziare.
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
                        // Reimport da Apple Foto: recupera la marcatura degli
                        // screenshot anche per gli elementi già presenti.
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
                    (Slot::New, None) => continue, // escluso sopra
                };
                match res {
                    Ok(p) => {
                        t.dates.push((idx, p.meta_time));
                        // Riletto integro un blob segnato o con un'altra
                        // dimensione: il catalogo si corregge (segno tolto,
                        // dimensione vera), come per uno appena scritto.
                        db.insert_blob(
                            &p.blob.hash,
                            p.blob.codec,
                            p.blob.orig_size,
                            p.blob.stored_size,
                            p.blob.new || p.blob.reverified,
                        )?;
                        if p.blob.repaired {
                            // Un originale riparato conta una volta sola,
                            // anche se più file hanno lo stesso contenuto.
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
                            // Stesso contenuto di un elemento nel cestino.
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
        // Blocco confermato: i suoi conteggi passano all'avanzamento.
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

/// Controllo economico (nessuna lettura del contenuto) che l'originale di un
/// elemento già importato sia a posto: c'è, ha la dimensione registrata
/// (`known`, letta prima dal catalogo) e l'ultima verifica non l'ha segnato
/// come rovinato. Senza il catalogo in mano: solo il file system.
fn blob_looks_intact(lib: &Library, hash: &str, known: Option<&crate::store::KnownBlob>) -> bool {
    let Some(k) = known else {
        return false;
    };
    k.damaged.is_none()
        && std::fs::metadata(lib.store.path_for(hash)).is_ok_and(|m| m.len() == k.stored_size)
}

/// Quanto il catalogo dice di un file da importare, prima di controllare
/// i file sul disco (vedi `import_items_dated`).
enum Seen {
    New,
    Deleted,
    /// Già importato dalla stessa sorgente: elemento, hash e blob noto.
    Imported(i64, String, Option<crate::store::KnownBlob>),
}

/// Conteggi di un blocco di import, uniti all'avanzamento solo se il
/// blocco è confermato nel catalogo (vedi `import_items_dated`).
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
    /// Hash degli originali riparati (uno per contenuto).
    repaired: std::collections::HashSet<String>,
    written: Vec<Written>,
    written_hashes: std::collections::HashSet<String>,
    failures: Vec<String>,
    /// (posizione nell'elenco, id dell'elemento).
    ids: Vec<(usize, i64)>,
    /// (posizione nell'elenco, data di scatto e fuso letti dal file).
    dates: Vec<(usize, ShotTime)>,
}

/// Margine di spazio libero oltre agli originali: miniature, catalogo, WAL.
const SPACE_MARGIN: u64 = 256 * 1024 * 1024;

/// Spazio che un import richiede per `bytes` di file nuovi. Stima per
/// eccesso: i doppioni e la compressione ne usano meno.
pub fn space_needed(bytes: u64) -> u64 {
    bytes
        .saturating_add(bytes / 20)
        .saturating_add(SPACE_MARGIN)
}

/// Originale di un elemento già importato: hash e quanto ne sa il catalogo.
type ImportedBlob = (String, Option<crate::store::KnownBlob>);

/// Elementi controllati per blocco nella preparazione: un lettore del
/// catalogo non resta occupato a lungo e l'annullamento è rapido.
const PREFLIGHT_BATCH: usize = 2000;

/// Errore se lo spazio libero non basta (`free` sconosciuto: si prova).
/// L'errore ha il tipo [`ErrorKind::NoSpace`](crate::error::ErrorKind):
/// l'interfaccia offre "Importa comunque".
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

/// Controllo prima dell'import: lo spazio sul disco della libreria basta
/// per i file nuovi (quelli non ancora importati dalla stessa sorgente: un
/// reimport non chiede spazio)? Meglio rifiutare subito che fermarsi a
/// disco pieno. A blocchi, con l'avanzamento (fase "Preparazione") e
/// l'annullamento: falso se annullato. Con `skip_space_check` non fa nulla.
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

/// Byte dei file di `chunk` che l'import scriverà davvero: i nuovi e quelli
/// già importati dalla stessa sorgente il cui originale manca o è segnato
/// rovinato (vedi [`preflight`]).
fn bytes_to_write(lib: &Library, chunk: &[ImportItem]) -> Result<u64> {
    // Il lettore solo per le ricerche nel catalogo, non per il disco.
    // Un elemento già importato conta se il suo originale manca o è
    // segnato rovinato: l'import lo riscrive (vedi `blob_looks_intact`).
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

/// Durata massima del video di una Live Photo abbinata per nome.
const LIVE_MAX_MS: u64 = 6_000;

/// Indizi per abbinare foto e video di una Live Photo: l'identificativo che
/// l'iPhone scrive in entrambi, la data di scatto e il fuso letti dai
/// metadati.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveHints {
    pub content_id: Option<String>,
    pub taken_at: Option<i64>,
    /// Fuso scritto nel file (secondi rispetto a UTC), se c'è.
    pub tz_offset: Option<i32>,
}

impl LiveHints {
    /// `time`: data e fuso già letti dai metadati durante l'import, se ci
    /// sono; altrimenti si rileggono dal file.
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

/// Foto e video con lo stesso nome sono una Live Photo? Se entrambi hanno
/// l'identificativo deve coincidere; altrimenti, se entrambi hanno una data
/// di scatto, devono distare al massimo 2 secondi. I video salvano spesso
/// l'ora in UTC e le foto quella locale: una differenza di fuso (multipli di
/// 15 minuti, fino a 14 ore) non conta, ma solo se nessuno dei due ha
/// l'identificativo (un iPhone lo scrive sempre in entrambi) e se i fusi
/// scritti nei file sono diversi o uno manca (con lo stesso fuso le ore
/// sono confrontabili così come sono).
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

/// Identità di un file importato da cartella: percorso + dimensione + data di
/// modifica. Il solo percorso non basta: una scheda di memoria formattata e
/// riusata ripropone gli stessi nomi (IMG_0001.JPG) con foto diverse, che
/// altrimenti verrebbero scambiate per "già importate".
/// Restituisce anche la dimensione letta (per il controllo dello spazio).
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

/// Cartelle di sistema da non importare mai: cestini e indici di Windows e
/// macOS (anche su dischi esterni usati da un altro sistema). Senza
/// maiuscole/minuscole.
const SYSTEM_DIRS: &[&str] = &[
    "$recycle.bin",
    "system volume information",
    ".trashes",
    ".spotlight-v100",
    ".fseventsd",
    ".trash",
];

/// Esito della scansione di una cartella.
#[derive(Debug, Default)]
pub struct Scan {
    /// File supportati, ordinati.
    pub files: Vec<PathBuf>,
    /// Cartelle o file non leggibili: (percorso, errore).
    pub unreadable: Vec<(PathBuf, std::io::Error)>,
}

/// Elenca i file supportati in una cartella (ricorsivamente), ordinati, e
/// le cartelle che non si sono potute leggere. Se `cancel` diventa vero si
/// ferma subito e restituisce `None`.
pub fn scan_folder(root: &Path, cancel: &AtomicBool) -> Option<Scan> {
    let mut scan = Scan::default();
    let walk = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            // La cartella scelta dall'utente si importa sempre, anche se nascosta.
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            let lower = name.to_lowercase();
            // Salta file nascosti, cartelle di sistema e pacchetti di librerie
            // (vanno importati col loro importer).
            !name.starts_with('.')
                && !SYSTEM_DIRS.contains(&lower.as_str())
                && !lower.ends_with(".photoslibrary")
                && !lower.ends_with(".photoapp")
        });
    // Controllo a ogni voce: su dischi lenti o di rete la scansione dura minuti.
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
                // Un collegamento che gira in tondo non è un errore di lettura.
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

/// Messaggio per una cartella non leggibile. Su macOS un "operazione non
/// permessa" (EPERM) viene dalla privacy di sistema: serve l'accesso
/// completo al disco.
pub fn unreadable_message(path: &Path, err: &std::io::Error) -> String {
    if cfg!(target_os = "macos") && err.raw_os_error() == Some(1) {
        tr!(ScanNeedsFullDiskAccess, path = path.display())
    } else {
        tr!(ScanUnreadable, path = path.display(), error = err)
    }
}

/// Importa una cartella e collega le Live Photo (stessa base del nome: IMG_1.HEIC + IMG_1.MOV).
/// Prima un backup del catalogo, alla fine il controllo degli originali
/// scritti (vedi [`ImportGuard`]).
pub fn import_folder(
    lib: &Library,
    root: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<Progress> {
    import_folder_with(lib, root, ImportOptions::default(), cancel, on_progress)
}

/// Come [`import_folder`], con le opzioni (es. "Importa comunque").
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

/// Come [`import_folder`], con il nome della sorgente da scrivere nel
/// registro e un avanzamento di partenza (es. gli orfani non riconosciuti).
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
        // Solo nel registro: non sono file non importati (l'interfaccia le
        // mostra a parte, con `unreadable_dirs`).
        progress.log_only(msg);
    }
    let files = scan.files;
    // Una lettura dei metadati per file (identità e dimensione), in parallelo:
    // su dischi lenti o di rete conta.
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
    // Gli originali già scritti si ricontrollano anche se l'import si è
    // fermato per un errore.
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

/// Abbinamento delle Live Photo di una cartella: foto e video brevi con la
/// stessa base del nome nella stessa cartella, se identificativo o data
/// coincidono (vedi [`live_pair_ok`]). Le coppie già collegate si saltano;
/// gli indizi si leggono in parallelo (del video solo il box `moov`); i
/// collegamenti si scrivono in una sola transazione. La data di scatto è
/// quella letta dai metadati durante questo import; per i file non letti
/// ora (già in libreria) si rilegge dal file.
fn link_live_pairs(
    lib: &Library,
    files: &[PathBuf],
    ids: &[Option<i64>],
    dates: &[Option<ShotTime>],
) -> Result<()> {
    // (id, percorso, data e fuso dai metadati se già letti)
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
            // Già collegati (reimport): niente da rileggere. Una foto con
            // già un altro video Live lo tiene: sostituirlo renderebbe
            // invisibile il video di prima (è una parte, fuori dalla griglia).
            if db.live_video_id(*p)?.is_some() {
                continue;
            }
            // Stesso nome non basta: un video lungo accanto a una foto omonima
            // resta un video a sé. Le Live Photo durano pochi secondi.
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
        // Identificativi: decidono loro.
        assert!(live_pair_ok(
            &hints(Some("ABC"), Some(t)),
            &hints(Some("abc"), Some(t + 5000))
        ));
        assert!(!live_pair_ok(
            &hints(Some("ABC"), Some(t)),
            &hints(Some("XYZ"), Some(t))
        ));
        // Senza identificativi: date entro 2 secondi, anche con il fuso di mezzo.
        assert!(live_pair_ok(
            &hints(None, Some(t)),
            &hints(None, Some(t + 1))
        ));
        // Uno solo con l'identificativo: nessuna tolleranza per il fuso.
        assert!(!live_pair_ok(
            &hints(None, Some(t)),
            &hints(Some("X"), Some(t - 2 * 3600 + 1))
        ));
        assert!(live_pair_ok(
            &hints(None, Some(t)),
            &hints(Some("X"), Some(t + 2))
        ));
        // Fusi scritti in entrambi: la differenza di fuso conta solo se
        // sono diversi.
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
        // Una data sconosciuta: basta il nome.
        assert!(live_pair_ok(&hints(None, None), &hints(None, Some(t))));
    }

    /// Un'immagine PNG di prova (non compressa dall'archivio) in `dir`.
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
        ids[0].expect("importato")
    }

    /// Il controllo dello spazio conta anche gli elementi già importati il
    /// cui originale manca o è segnato rovinato: l'import li riscrive.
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
        // Segnato rovinato da una verifica.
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
        // File sparito.
        std::fs::remove_file(lib.store.path_for(&hash)).unwrap();
        assert_eq!(
            bytes_to_write(&lib, std::slice::from_ref(&item)).unwrap(),
            size
        );
    }

    /// Il controllo di fine import usa il codec del catalogo per l'hash e
    /// salta gli originali che il catalogo non ha più (eliminati nel
    /// frattempo): nessun falso "rovinato".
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
                // Salvato da un altro elemento con un altro codec.
                written(&hash, Codec::Zstd),
                // Eliminato definitivamente durante l'import: niente file né riga.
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
            // Da amministratore (alcune CI) i permessi non contano.
            if std::fs::read_dir(&locked).is_ok() && unsafe { libc::geteuid() } == 0 {
                return;
            }
            assert_eq!(s.unreadable.len(), 1);
            let msg = unreadable_message(&s.unreadable[0].0, &s.unreadable[0].1);
            assert!(msg.contains("chiusa"), "{msg}");
        }
    }
}
