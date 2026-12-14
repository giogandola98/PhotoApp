//! Ripristino da una copia di sicurezza in formato repository (cartella
//! cifrata, S3) in una cartella nuova e vuota, o con un ripristino interrotto
//! della stessa libreria: mai dentro una libreria esistente. Lo specchio non
//! passa di qui: è già una libreria che si apre.
//!
//! La destinazione non è fidata. Ogni byte scaricato si confronta con
//! l'impronta scritta nel manifesto (autenticato, se la copia è cifrata) o
//! nell'indice che il manifesto cita; il catalogo si controlla prima di
//! aprirlo come libreria; i nomi e i percorsi si controllano prima di
//! scrivere; alla fine ogni originale si verifica contro il suo hash.
//!
//! Un ripristino interrotto riprende: la cartella tiene un marcatore
//! (`.photoapp-restore/`) e gli originali già scritti con la dimensione
//! giusta non si riscaricano (si verificano comunque alla fine). Se nel
//! frattempo la copia ha fatto altri giri, catalogo e copie di lavoro si
//! riscaricano dal manifesto nuovo.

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

/// Cartella di lavoro dentro la cartella del ripristino (tolta alla fine).
pub const WORK_DIR: &str = ".photoapp-restore";
/// Marcatore del ripristino in corso: libreria e manifesto della copia.
const WORK_MARKER: &str = "restore.json";
/// Tetti ai byte scaricati e decompressi: un catalogo o un indice ostile non
/// deve riempire il disco o la memoria (il manifesto ne dà solo l'impronta).
const CATALOG_MAX: u64 = 16 << 30;
const INDEX_MAX: u64 = 1 << 30;
/// Margine di spazio libero oltre ai byte da scaricare.
const SPACE_MARGIN: u64 = 512 << 20;

/// Come si sblocca una copia cifrata.
pub enum Credential {
    Password(SecretString),
    /// Il file della chiave di recupero (o solo la riga `AGE-SECRET-KEY-1…`).
    RecoveryKey(SecretString),
}

/// Copia aperta e sbloccata, pronta per il ripristino.
pub struct Source {
    layout: Layout,
    identity: Option<age::x25519::Identity>,
    library_id: String,
    head: Marker,
    index: Vec<IndexEntry>,
}

/// Cosa c'è nella copia, per la procedura guidata.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub encrypted: bool,
    /// Data dell'ultimo giro (secondi Unix).
    pub updated_at: i64,
    /// Falso se l'ultimo giro non ha copiato tutto.
    pub complete: bool,
    pub objects: u64,
    /// Byte da scaricare (sulla destinazione).
    pub bytes: u64,
}

/// Fase del ripristino, per la barra di avanzamento.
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

/// Resoconto del ripristino.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub originals: u64,
    pub edits: u64,
    pub bytes: u64,
    /// Originali citati dal catalogo che la copia non ha (copia non completa).
    pub missing: u64,
    /// File che non si sono potuti scaricare o che non hanno passato la
    /// verifica (hash dell'originale o nome sulla destinazione).
    pub failed: Vec<String>,
    /// Copie di lavoro saltate: nome non valido nell'indice o che questo
    /// sistema non accetta (copia fatta su un altro sistema operativo).
    pub skipped: u64,
    /// Vero se l'utente ha annullato: si può riprendere.
    pub cancelled: bool,
}

/// Lavoro in corso nella cartella: si riprende solo la stessa libreria.
#[derive(Serialize, Deserialize, PartialEq, Clone)]
struct WorkMarker {
    library_id: String,
    seq: u64,
    /// Catalogo e copie di lavoro ancora da aggiornare a questo manifesto
    /// (ripresa dopo altri giri della copia, non ancora finita): resta vero
    /// anche se il ripristino si interrompe di nuovo.
    #[serde(default)]
    refresh: bool,
}

/// La chiave dal file di recupero (o la chiave da sola).
fn recovery_token(text: &str) -> Option<&str> {
    text.split_whitespace()
        .find(|w| w.starts_with("AGE-SECRET-KEY-1"))
}

/// Apre la copia: descrizione, chiave (con la password o la chiave di
/// recupero, se cifrata), manifesto e indice, tutti controllati. `pinned`:
/// la chiave pubblica fissata in locale per una destinazione configurata.
pub fn open(remote: &dyn Remote, cred: Option<&Credential>, pinned: Option<&str>) -> Result<Source> {
    remote.probe()?;
    let Some((library_id, recipient)) = layout::describe(remote)? else {
        return Err(BackupError::Missing.into());
    };
    // La descrizione non è autenticata: chi può scrivere sulla destinazione
    // può togliere la chiave e far passare una copia sua per buona. Una
    // destinazione configurata deve dichiarare la chiave fissata; con una
    // password o una chiave di recupero ci si aspetta una copia cifrata.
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
            // Una chiave di recupero di un'altra copia non apre questa.
            if !crypto::identity_matches(&id, r) {
                return Err(BackupError::WrongPassword.into());
            }
            Some(id)
        }
    };
    let layout = Layout::Repository(identity.as_ref().map(Keys::from_identity));
    let head = layout.read_head(remote)?.ok_or(BackupError::Missing)?;
    let (Some(name), Some(hash)) = (head.index.as_deref(), head.index_hash.as_deref()) else {
        // Creata ma mai arrivata alla fine di un giro: niente da ripristinare.
        return Err(BackupError::Missing.into());
    };
    if head.catalog.is_none() || head.catalog_hash.is_none() {
        return Err(BackupError::Missing.into());
    }
    let f = download(remote, name, hash, INDEX_MAX, tempfile::tempfile()?, &AtomicBool::new(false))?;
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
            .fold((0u64, 0u64), |(n, b), e| (n.saturating_add(1), b.saturating_add(e.size)));
        Summary {
            encrypted: self.identity.is_some(),
            updated_at: self.head.updated_at,
            complete: self.head.complete,
            objects,
            bytes,
        }
    }
}

/// Scrittore che calcola BLAKE3 e conta i byte, e si ferma all'annullamento
/// o oltre `cap` byte.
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
            return Err(std::io::Error::other("ripristino annullato"));
        }
        if self.n.saturating_add(b.len() as u64) > self.cap {
            return Err(std::io::Error::other("file più grande del previsto"));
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

/// Scarica `name` in `file`, al massimo `cap` byte, controlla BLAKE3 dei
/// byte ricevuti (dal manifesto o dall'indice) e restituisce il file
/// riavvolto. Con la dimensione dall'indice, `cap` è quella dimensione.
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

/// Byte in chiaro di un file scaricato e già controllato.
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

/// Copia `src` in `dest` passando da un file temporaneo accanto, con fsync:
/// un file finale c'è tutto o non c'è. Più di `cap` byte è un errore.
fn write_atomic(dest: &Path, src: &mut dyn Read, cap: u64) -> Result<u64> {
    let dir = dest.parent().context("percorso del ripristino")?;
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

/// File che i sistemi mettono da soli in una cartella: non la rendono
/// "non vuota".
fn is_system_file(name: &str) -> bool {
    name.starts_with('.') || name.eq_ignore_ascii_case("desktop.ini") || name.eq_ignore_ascii_case("Thumbs.db")
}

/// Cosa fare nella cartella scelta.
#[derive(Debug, PartialEq)]
enum Resume {
    /// Cartella vuota, o ripresa dello stesso manifesto.
    Same,
    /// Ripresa della stessa libreria, ma la copia ha fatto altri giri:
    /// catalogo e copie di lavoro si riscaricano.
    Newer,
}

/// La cartella scelta va bene: vuota (a parte i file di sistema), oppure
/// con un ripristino interrotto della stessa libreria.
fn prepare_target(target: &Path, marker: &WorkMarker) -> Result<Resume> {
    fs::create_dir_all(target)?;
    let work = target.join(WORK_DIR);
    let current = fs::read(work.join(WORK_MARKER))
        .ok()
        .and_then(|b| serde_json::from_slice::<WorkMarker>(&b).ok());
    let resume = match current {
        Some(c) if c.library_id == marker.library_id && c.seq == marker.seq => {
            return Ok(if c.refresh { Resume::Newer } else { Resume::Same });
        }
        Some(c) if c.library_id == marker.library_id => Resume::Newer,
        _ => {
            // Mai scrivere dentro una libreria o una cartella con altri file
            // (anche un ripristino interrotto di un'altra libreria).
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
    write_atomic(&work.join(WORK_MARKER), &mut serde_json::to_vec(m)?.as_slice(), 1 << 20)?;
    Ok(())
}

/// Oggetti di un catalogo che eseguono codice: trigger, viste e tabelle
/// virtuali (le sole tabelle senza pagina radice), come (tipo, nome, sql).
/// Si riconoscono dalla struttura, non dal testo SQL.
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

/// Controlla il catalogo scaricato prima di aprirlo come libreria: integro,
/// di una versione che l'app conosce e, se la copia non è cifrata (quindi
/// non autenticata), senza trigger, viste o tabelle virtuali diverse da
/// quelle che l'app stessa crea.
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
    // Versione letta su questa connessione (con trusted_schema spento), non
    // con l'apertura normale della libreria.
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
    // Schema di riferimento: un catalogo nuovo creato dall'app.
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
        log::warn!("ripristino: catalogo con oggetti dello schema sconosciuti");
        return Err(bad());
    }
    Ok(())
}

/// Originali citati dal catalogo: hash, codec e dimensione.
fn catalog_blobs(path: &Path) -> Result<Vec<(String, Codec, u64)>> {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    c.execute_batch("PRAGMA trusted_schema = OFF;")?;
    let mut st = c.prepare("SELECT hash, codec, stored_size FROM blobs")?;
    let rows = st
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (hash, codec, size) in rows {
        // Nomi solo esadecimali: diventano percorsi sul disco.
        if !is_valid_hash(&hash) {
            bail!(photocore::tr!(InvalidBackup));
        }
        let size = u64::try_from(size).map_err(|_| anyhow::anyhow!(photocore::tr!(InvalidBackup)))?;
        out.push((hash, Codec::parse(&codec)?, size));
    }
    Ok(out)
}

/// Percorso nella libreria di una copia di lavoro (`edits/…`), controllato.
fn edit_path(target: &Path, rel: &str) -> Option<PathBuf> {
    if !rel.starts_with("edits/") || check_rel(rel).is_err() {
        return None;
    }
    Some(rel.split('/').fold(target.to_path_buf(), |p, part| p.join(part)))
}

/// Esito di un file: errore della destinazione (il ripristino si ferma e si
/// riprende) o di questo file soltanto.
enum Step {
    Done(u64),
    Cancelled,
    Failed,
}

fn step(remote: &dyn Remote, target: &Path, res: Result<u64>, cancel: &AtomicBool, what: &str) -> Result<Step> {
    match res {
        Ok(n) => Ok(Step::Done(n)),
        Err(_) if cancel.load(Ordering::SeqCst) => Ok(Step::Cancelled),
        Err(e) if crate::engine::is_unreachable(&e) => Err(e),
        // Destinazione sparita o disco pieno: tutti i file seguenti
        // fallirebbero uno a uno. Ci si ferma e si riprende.
        Err(e) if remote.probe().is_err() => {
            log::warn!("ripristino: destinazione non raggiungibile ({what}): {e:#}");
            Err(BackupError::Unreachable.into())
        }
        Err(_) if photocore::store::free_space(target).is_some_and(|f| f < SPACE_MARGIN / 4) => {
            Err(BackupError::NoSpace.into())
        }
        Err(e) => {
            log::warn!("ripristino: {what}: {e:#}");
            Ok(Step::Failed)
        }
    }
}

/// Ripristina la copia in `target` (cartella nuova e vuota, o con un
/// ripristino interrotto della stessa copia). Alla fine `target` è una
/// libreria apribile, con lo stesso identificativo della libreria d'origine:
/// la copia di sicurezza può continuare da lì.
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

    // 1. Catalogo (dal manifesto), controllato prima di tutto il resto. Su
    // una ripresa dopo altri giri della copia si sostituisce con il nuovo.
    on(&Progress {
        phase: Phase::Catalog,
        done: 0,
        total: 1,
        bytes: 0,
    });
    let db = target.join("library.db");
    if resume == Resume::Newer || !db.exists() {
        let name = src.head.catalog.as_deref().context("catalogo")?;
        let hash = src.head.catalog_hash.as_deref().context("catalogo")?;
        let staged = work.join("library.db");
        let res = (|| -> Result<()> {
            let f = download(remote, name, hash, CATALOG_MAX, tempfile::tempfile_in(&work)?, cancel)?;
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
    let present = |hash: &str, size: u64| fs::metadata(path_of(hash)).is_ok_and(|m| m.len() == size);

    // 2. Copie di lavoro dall'indice (nomi e percorsi controllati).
    let mut edits: Vec<(&IndexEntry, PathBuf)> = Vec::new();
    for e in src.index.iter().filter(|e| e.missing_since.is_none()) {
        let Some(rel) = e.plain.as_deref().filter(|p| !is_valid_hash(p)) else {
            continue;
        };
        match edit_path(target, rel) {
            Some(p) if e.name == src.layout.edit_name(rel) => edits.push((e, p)),
            _ => {
                log::warn!("ripristino: copia di lavoro con un nome non valido");
                rep.skipped += 1;
            }
        }
    }

    // Spazio: quello che manca ancora da scaricare, più un margine.
    let needed = blobs
        .iter()
        .filter(|(h, _, size)| !present(h, *size))
        .map(|(_, _, size)| *size)
        .chain(edits.iter().map(|(e, _)| e.size))
        .fold(SPACE_MARGIN, u64::saturating_add);
    if photocore::store::free_space(target).is_some_and(|free| free < needed) {
        return Err(BackupError::NoSpace.into());
    }

    // 3. Originali: dall'indice, per hash in chiaro.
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
        // Il nome deve essere quello che la chiave dà a questo originale:
        // un indice non può far scrivere un altro file al suo posto.
        if e.name != src.layout.blob_name(hash) {
            rep.failed.push(hash.clone());
            continue;
        }
        let dest = path_of(hash);
        let res = (|| -> Result<u64> {
            let f = download(remote, &e.name, &e.hash, e.size, tempfile::tempfile_in(&work)?, cancel)?;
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

    // 4. Copie di lavoro degli editor esterni. Su una ripresa dopo altri giri
    // si riscaricano tutte: possono essere cambiate.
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
            let f = download(remote, &e.name, &e.hash, e.size, tempfile::tempfile_in(&work)?, cancel)?;
            // Un file in chiaro non è più grande di quello cifrato.
            write_atomic(dest, &mut plain(f, id, false)?, e.size)?;
            Ok(e.size)
        })();
        // Nome che questo sistema non accetta (copia fatta altrove): resta
        // tale a ogni ripresa, si salta come i nomi non validi.
        let rel = e.plain.as_deref().unwrap_or_default();
        let res = match res {
            Err(err) if !crate::engine::portable_name(rel) && crate::engine::is_name_refused(&err) => {
                log::warn!("ripristino: copia di lavoro con un nome che questo sistema non accetta: {err:#}");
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

    // Catalogo e copie di lavoro aggiornati: una ripresa non li riscarica
    // (una copia di lavoro non scaricata può essere quella vecchia).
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

    // 5. Verifica completa: ogni originale contro il suo hash.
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
            // Byte sbagliati: al prossimo tentativo si riscarica.
            Ok(false) => {
                let _ = fs::remove_file(&path);
                true
            }
            // Non si è potuto leggere: il file resta, si riprova.
            Err(e) => {
                log::warn!("ripristino: verifica non riuscita ({hash}): {e:#}");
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
        // Finito: niente marcatore, la cartella è una libreria qualsiasi. Se
        // la cartella di lavoro non si toglie la libreria è comunque intera.
        if let Err(e) = fs::remove_dir_all(&work) {
            log::warn!("ripristino: cartella di lavoro non tolta: {e:#}");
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
        assert_eq!(edit_path(t, "edits/a/b.tif"), Some(t.join("edits").join("a").join("b.tif")));
        for bad in ["edits/../x", "/edits/a", "originals/ab/c", "edits/a\\b", "edits/c:d", "edits//a"] {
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
        c.execute_batch(
            "CREATE TRIGGER t AFTER INSERT ON assets BEGIN DELETE FROM assets; END;",
        )
        .unwrap();
        drop(c);
        assert!(check_catalog(&db, dir.path(), false).is_err());
        // Una copia cifrata è autenticata dal manifesto.
        check_catalog(&db, dir.path(), true).unwrap();
    }

    #[test]
    fn the_reference_schema_is_the_current_one() {
        // Lo schema di riferimento per i cataloghi non autenticati è quello
        // di un catalogo nuovo: se la versione cambia, un catalogo copiato da
        // una versione precedente può avere trigger diversi e verrebbe
        // rifiutato. Aggiornare questo test dopo averci pensato.
        assert_eq!(photocore::db::SCHEMA_VERSION, 5);
    }

    #[test]
    fn a_catalog_with_a_virtual_table_written_in_lowercase_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.db");
        drop(photocore::db::Db::open(&db).unwrap());
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch("create   virtual table x using fts5(a);").unwrap();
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
            rusqlite::Connection::open(&db).unwrap().execute_batch(sql).unwrap();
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
        // Stessa libreria, manifesto più nuovo: si riprende.
        let newer = WorkMarker {
            library_id: "lib".into(),
            seq: 7,
            refresh: false,
        };
        assert_eq!(prepare_target(&t, &newer).unwrap(), Resume::Newer);
        // Interrotto prima di aver aggiornato catalogo e copie di lavoro:
        // la ripresa li aggiorna ancora.
        assert_eq!(prepare_target(&t, &newer).unwrap(), Resume::Newer);
        write_marker(&t.join(WORK_DIR), &newer).unwrap();
        assert_eq!(prepare_target(&t, &newer).unwrap(), Resume::Same);
        // Un'altra libreria no.
        let other = WorkMarker {
            library_id: "altra".into(),
            seq: 7,
            refresh: false,
        };
        fs::write(t.join("library.db"), b"x").unwrap();
        assert_eq!(crate::engine::error_code(&prepare_target(&t, &other).unwrap_err()), "not_empty");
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
