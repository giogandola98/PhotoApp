//! Ripristino da una copia di sicurezza in formato repository (cartella
//! cifrata, S3) in una cartella nuova e vuota: mai dentro una libreria
//! esistente. Lo specchio non passa di qui: è già una libreria che si apre.
//!
//! La destinazione non è fidata. Ogni byte scaricato si confronta con
//! l'impronta scritta nel manifesto (autenticato, se la copia è cifrata) o
//! nell'indice che il manifesto cita; il catalogo si controlla prima di
//! aprirlo come libreria; i nomi e i percorsi si controllano prima di
//! scrivere; alla fine ogni originale si verifica contro il suo hash.
//!
//! Un ripristino interrotto riprende: la cartella tiene un marcatore
//! (`.photoapp-restore/`) e i file già scritti con la dimensione giusta non
//! si riscaricano (si verificano comunque alla fine).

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
/// Tetti ai byte decompressi: un catalogo o un indice ostile non deve
/// riempire il disco.
const CATALOG_MAX: u64 = 64 << 30;
const INDEX_MAX: u64 = 4 << 30;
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
    /// Vero se l'utente ha annullato: si può riprendere.
    pub cancelled: bool,
}

/// Lavoro in corso nella cartella: si riprende solo lo stesso ripristino.
#[derive(Serialize, Deserialize, PartialEq)]
struct WorkMarker {
    library_id: String,
    seq: u64,
}

/// La chiave dal file di recupero (o la chiave da sola).
fn recovery_token(text: &str) -> Option<&str> {
    text.split_whitespace()
        .find(|w| w.starts_with("AGE-SECRET-KEY-1"))
}

/// Apre la copia: descrizione, chiave (con la password o la chiave di
/// recupero, se cifrata), manifesto e indice, tutti controllati.
pub fn open(remote: &dyn Remote, cred: Option<&Credential>) -> Result<Source> {
    remote.probe()?;
    let Some((library_id, recipient)) = layout::describe(remote)? else {
        return Err(BackupError::Missing.into());
    };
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
    let f = download(remote, name, hash, None, tempfile::tempfile()?, &AtomicBool::new(false))?;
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
            .fold((0, 0), |(n, b), e| (n + 1, b + e.size));
        Summary {
            encrypted: self.identity.is_some(),
            updated_at: self.head.updated_at,
            complete: self.head.complete,
            objects,
            bytes,
        }
    }
}

/// Scrittore che calcola BLAKE3 e conta i byte, e si ferma all'annullamento.
struct Hashing<'a, W: Write> {
    inner: W,
    hasher: blake3::Hasher,
    n: u64,
    cancel: &'a AtomicBool,
}

impl<W: Write> Write for Hashing<'_, W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("ripristino annullato"));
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

/// Scarica `name` in `file`, controlla dimensione e BLAKE3 dei byte
/// ricevuti (dal manifesto o dall'indice) e restituisce il file riavvolto.
fn download(
    remote: &dyn Remote,
    name: &str,
    hash: &str,
    size: Option<u64>,
    mut file: File,
    cancel: &AtomicBool,
) -> Result<File> {
    check_rel(name)?;
    let (n, h) = {
        let mut w = Hashing {
            inner: BufWriter::new(&mut file),
            hasher: blake3::Hasher::new(),
            n: 0,
            cancel,
        };
        remote.get(name, &mut w)?;
        w.flush()?;
        (w.n, w.hasher.finalize().to_hex().to_string())
    };
    if size.is_some_and(|s| s != n) || h != hash {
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

/// La cartella scelta va bene: vuota (a parte i file nascosti di sistema),
/// oppure con un ripristino interrotto della stessa copia.
fn prepare_target(target: &Path, marker: &WorkMarker) -> Result<()> {
    fs::create_dir_all(target)?;
    let work = target.join(WORK_DIR);
    let current = fs::read(work.join(WORK_MARKER))
        .ok()
        .and_then(|b| serde_json::from_slice::<WorkMarker>(&b).ok());
    if current.as_ref() == Some(marker) {
        return Ok(());
    }
    // Mai scrivere dentro una libreria o una cartella con altri file (anche
    // un ripristino interrotto di un'altra copia).
    let busy = fs::read_dir(target)?.filter_map(|e| e.ok()).any(|e| {
        let name = e.file_name();
        let name = name.to_string_lossy();
        !name.starts_with('.') || name == WORK_DIR
    });
    if busy {
        return Err(BackupError::NotEmpty.into());
    }
    fs::create_dir_all(&work)?;
    let mut f = File::create(work.join(WORK_MARKER))?;
    f.write_all(&serde_json::to_vec(marker)?)?;
    f.sync_all()?;
    Ok(())
}

/// Trigger, viste e tabelle virtuali di un catalogo: (tipo, nome, sql).
fn schema_objects(c: &rusqlite::Connection) -> Result<Vec<(String, String, Option<String>)>> {
    let mut st = c.prepare(
        "SELECT type, name, sql FROM sqlite_master
         WHERE type IN ('trigger', 'view') OR sql LIKE 'CREATE VIRTUAL%'",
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
    let version = photocore::db::Db::open_reader(path)?.schema_version().map_err(|_| bad())?;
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
        out.push((hash, Codec::parse(&codec)?, size.max(0) as u64));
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

fn step(res: Result<u64>, cancel: &AtomicBool, what: &str) -> Result<Step> {
    match res {
        Ok(n) => Ok(Step::Done(n)),
        Err(_) if cancel.load(Ordering::SeqCst) => Ok(Step::Cancelled),
        Err(e) if crate::engine::is_unreachable(&e) => Err(e),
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
    prepare_target(
        target,
        &WorkMarker {
            library_id: src.library_id.clone(),
            seq: src.head.seq,
        },
    )?;
    let work = target.join(WORK_DIR);
    let id = src.identity.as_ref();

    // Spazio: tutto ciò che c'è da scaricare, più un margine.
    let needed = src.summary().bytes.saturating_add(SPACE_MARGIN);
    if let Some(free) = photocore::store::free_space(target) {
        if free < needed {
            return Err(BackupError::NoSpace.into());
        }
    }

    // 1. Catalogo (dal manifesto), controllato prima di tutto il resto.
    on(&Progress {
        phase: Phase::Catalog,
        done: 0,
        total: 1,
        bytes: 0,
    });
    let db = target.join("library.db");
    if !db.exists() {
        let name = src.head.catalog.as_deref().context("catalogo")?;
        let hash = src.head.catalog_hash.as_deref().context("catalogo")?;
        let f = download(remote, name, hash, None, tempfile::tempfile_in(&work)?, cancel)?;
        let staged = work.join("library.db");
        write_atomic(&staged, &mut plain(f, id, true)?, CATALOG_MAX)?;
        check_catalog(&staged, &work, id.is_some())?;
        fs::rename(&staged, &db)?;
    }
    let blobs = catalog_blobs(&db)?;

    // 2. Originali: dall'indice, per hash in chiaro.
    let by_plain: HashMap<&str, &IndexEntry> = src
        .index
        .iter()
        .filter_map(|e| e.plain.as_deref().map(|p| (p, e)))
        .collect();
    let store_root = target.join("originals");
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
        let dest = store_root.join(&hash[..2]).join(hash);
        if fs::metadata(&dest).is_ok_and(|m| m.len() == *size) {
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
        let res = (|| -> Result<u64> {
            let f = download(remote, &e.name, &e.hash, Some(e.size), tempfile::tempfile_in(&work)?, cancel)?;
            let n = write_atomic(&dest, &mut plain(f, id, false)?, *size)?;
            if n != *size {
                let _ = fs::remove_file(&dest);
                bail!("{}: {hash}", photocore::tr!(BackupVerifyFailed));
            }
            Ok(e.size)
        })();
        match step(res, cancel, hash)? {
            Step::Done(n) => {
                rep.originals += 1;
                rep.bytes += n;
            }
            Step::Cancelled => {
                rep.cancelled = true;
                return Ok(rep);
            }
            Step::Failed => rep.failed.push(hash.clone()),
        }
    }

    // 3. Copie di lavoro degli editor esterni.
    let edits: Vec<(&IndexEntry, PathBuf)> = src
        .index
        .iter()
        .filter(|e| e.missing_since.is_none())
        .filter_map(|e| {
            let rel = e.plain.as_deref()?;
            if is_valid_hash(rel) {
                return None;
            }
            match edit_path(target, rel) {
                Some(p) if e.name == src.layout.edit_name(rel) => Some((e, p)),
                _ => {
                    log::warn!("ripristino: copia di lavoro con un nome non valido");
                    None
                }
            }
        })
        .collect();
    let total = edits.len() as u64;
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
        if dest.exists() {
            rep.edits += 1;
            continue;
        }
        let res = (|| -> Result<u64> {
            let f = download(remote, &e.name, &e.hash, Some(e.size), tempfile::tempfile_in(&work)?, cancel)?;
            // Un file in chiaro non è più grande di quello cifrato.
            write_atomic(dest, &mut plain(f, id, false)?, e.size)?;
            Ok(e.size)
        })();
        match step(res, cancel, &e.name)? {
            Step::Done(n) => {
                rep.edits += 1;
                rep.bytes += n;
            }
            Step::Cancelled => {
                rep.cancelled = true;
                return Ok(rep);
            }
            Step::Failed => rep.failed.push(e.name.clone()),
        }
    }

    // 4. Verifica completa: ogni originale contro il suo hash.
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
        if !store.verify(hash, *codec).unwrap_or(false) {
            // Al prossimo tentativo si riscarica.
            let _ = fs::remove_file(&path);
            rep.originals = rep.originals.saturating_sub(1);
            if !rep.failed.contains(hash) {
                rep.failed.push(hash.clone());
            }
        }
    }
    if rep.failed.is_empty() {
        // Finito: niente marcatore, la cartella è una libreria qualsiasi.
        fs::remove_dir_all(&work)?;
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
