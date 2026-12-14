//! Un giro di copia di sicurezza verso una destinazione.
//!
//! Formato "specchio" (cartella non cifrata): la destinazione è una libreria
//! apribile, `<Nome>.photoapp/` con
//! - `originals/ab/<hash>`: i byte memorizzati, identici a quelli locali;
//! - `library.db`: catalogo, scritto alla fine di ogni giro che arriva in
//!   fondo (se il giro non ha copiato tutto, il marcatore lo dice con
//!   `complete: false` e il catalogo può citare originali non ancora qui);
//! - `backups/library-<UTC>.db`: un catalogo al giorno (conservazione a scalare);
//! - `edits/`: copie di lavoro degli editor esterni;
//! - `photoapp-backup.json`: il marcatore.
//!
//! Regole di sicurezza:
//! - si scrive solo in una cartella vuota o con il marcatore di questa
//!   libreria e di questa installazione (subentrare va chiesto); una copia
//!   che c'era e non si trova più non si rifà da capo senza conferma (può
//!   essere un disco non collegato, con al suo posto una cartella vuota);
//! - ogni originale si verifica prima o durante la copia (un file rovinato
//!   non va a sostituire nulla) e si rilegge dopo averlo scritto; si
//!   registra come copiato solo dopo che è durevole sulla destinazione;
//! - un originale che non è più nella libreria si cancella dalla copia solo
//!   dopo 30 giorni e se è sparito prima del catalogo conservato più vecchio
//!   (vedi `apply_deletes`), mai finché il file è ancora sul disco locale, mai in un
//!   giro con originali rovinati, e mai troppi in una volta senza conferma;
//! - una volta al giorno si controlla che i file creduti copiati ci siano
//!   ancora sulla destinazione (con la dimensione giusta).
//!
//! Lo stesso giro scrive anche il formato repository (S3, cartella
//! cifrata): vedi [`crate::layout`] per nomi, cifratura e manifesti.
//!
//! Prestazioni: se il catalogo non è cambiato dall'ultimo giro completo
//! (vedi `Library::catalog_mark`) non si rifà la sua copia né la si
//! ricarica; gli originali si rendono durevoli a blocchi (una barriera ogni
//! [`BATCH_FILES`] file o [`BATCH_BYTES`] byte) invece che uno per uno.

use crate::layout::Layout;
use crate::remote::{Remote, TEMP_PREFIX};
use crate::state::{now, Destination, Done, RunEnd, State};
use anyhow::{bail, Context, Result};
use photocore::store::{is_valid_hash, Codec, Damage};
use photocore::Library;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Nome del marcatore nella destinazione (lo stesso che una libreria
/// riconosce e "stacca" se la copia viene aperta).
pub const MARKER: &str = photocore::library::BACKUP_MARKER;
/// Marcatore di una copia aperta come libreria (e quindi staccata).
const MARKER_DETACHED: &str = photocore::library::BACKUP_MARKER_DETACHED;
/// Il marcatore si legge da una destinazione non fidata: oltre questa
/// dimensione non è nostro.
const MARKER_MAX: u64 = 64 * 1024;
/// Versione del formato della copia.
pub const FORMAT: u32 = 1;
/// Dopo quanto un originale tolto dalla libreria sparisce anche dalla copia,
/// e solo quando nessun catalogo conservato in `backups/` può ancora citarlo.
pub const DELETE_AFTER_SECS: i64 = 30 * 86_400;
/// Oltre questa quota (o [`MASS_DELETE_MAX`]) di originali spariti in un
/// solo giro non si segna nulla senza conferma: può essere un catalogo
/// sbagliato, non migliaia di eliminazioni volute. Sotto [`MASS_DELETE_MIN`]
/// la conferma non serve mai (librerie piccole).
pub const MASS_DELETE_FRACTION: f64 = 0.05;
pub const MASS_DELETE_MAX: usize = 500;
pub const MASS_DELETE_MIN: usize = 5;
/// Originali scritti tra una barriera di durabilità e l'altra.
pub const BATCH_FILES: usize = 256;
pub const BATCH_BYTES: u64 = 256 << 20;
/// Ogni quanto si controllano i file presenti sulla destinazione.
pub const CHECK_EVERY_SECS: i64 = 86_400;
/// Un catalogo in `backups/` al massimo ogni tanto (la conservazione ne
/// tiene comunque uno al giorno).
pub const SNAPSHOT_EVERY_SECS: i64 = 20 * 3600;

/// Byte letti a ogni passo dalle sorgenti locali.
const CHUNK: usize = 1 << 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Marker {
    pub format: u32,
    pub kind: String,
    pub library_id: String,
    pub destination_id: String,
    pub writer: String,
    /// Vero solo dopo un giro che ha copiato tutto: durante un giro, e dopo
    /// uno che ha lasciato indietro qualcosa, la copia può avere originali
    /// più nuovi di `library.db` o mancare di qualcuno che il catalogo cita.
    pub complete: bool,
    pub updated_at: i64,
    pub app_version: String,
    /// Cresce a ogni scrittura del marcatore (vedi [`State::marker_seq`]);
    /// 0 nei marcatori scritti prima che esistesse.
    #[serde(default)]
    pub seq: u64,
    /// Repository: catalogo più recente e impronta BLAKE3 dei suoi byte
    /// sulla destinazione (il manifesto è autenticato, il catalogo così
    /// anche).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_hash: Option<String>,
    /// Repository: indice degli oggetti più recente e sua impronta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_hash: Option<String>,
    /// Repository cifrato: MAC del manifesto (vedi `layout`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// L'utente ha confermato di subentrare a un'altra installazione che
    /// scriveva su questa destinazione.
    pub take_over: bool,
    /// L'utente ha confermato di rifare da capo una copia che non si trova
    /// più (vedi [`BackupError::Missing`]). Non vale come subentro.
    pub restart: bool,
    /// L'utente ha confermato le eliminazioni sospese (troppe in un giro).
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
    /// Originali trovati già identici sulla destinazione (non ricaricati).
    pub adopted: u64,
    pub bytes: u64,
    /// Originali rovinati o illeggibili nella libreria: non copiati.
    pub damaged: Vec<String>,
    /// Originali ancora da copiare (giro interrotto o saltati).
    pub remaining: u64,
    /// File non copiati per un errore locale (lettura, nome non valido):
    /// si riprovano al prossimo giro.
    pub failed: u64,
    /// Oggetti eliminati dalla copia in questo giro.
    pub deleted: u64,
    /// Originali spariti dalla libreria in attesa di conferma (troppi).
    pub held_deletes: u64,
    /// Giro breve: catalogo non cambiato, niente da copiare.
    pub quick: bool,
    /// `remaining` è stato contato (il giro è arrivato agli originali, o
    /// non c'era niente da copiare).
    #[serde(skip)]
    pub counted: bool,
}

impl Report {
    /// Tutto copiato e verificato.
    pub fn is_complete(&self) -> bool {
        self.remaining == 0 && self.failed == 0 && self.damaged.is_empty()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// Arrivato in fondo: vedi [`Report::is_complete`].
    Complete(Report),
    Cancelled(Report),
    /// Un'altra installazione (o una copia della libreria) scrive qui.
    NeedsTakeOver {
        updated_at: i64,
    },
}

/// Errori che l'interfaccia spiega a parte: il codice (vedi [`BackupError::code`])
/// è quello che finisce in `last_error` e che l'interfaccia traduce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupError {
    /// Cartella non vuota e senza marcatore: non è una copia di PhotoApp.
    NotEmpty,
    /// Marcatore di un'altra libreria.
    OtherLibrary,
    /// Formato della copia più nuovo di questa versione.
    TooNew,
    /// Marcatore illeggibile o troppo grande.
    BadMarker,
    /// La copia c'era e non si trova più (disco diverso, cartella vuota al
    /// posto del disco non collegato, copia cancellata): serve conferma.
    Missing,
    /// La copia è stata aperta come libreria e da allora è a sé.
    Detached,
    /// La destinazione non è raggiungibile (disco non collegato, rete).
    Unreachable,
    /// L'identificativo della libreria è cambiato durante il giro.
    LibraryChanged,
    /// La destinazione dichiara una chiave (o l'assenza di cifratura)
    /// diversa da quella fissata alla configurazione: non si scrive.
    KeyChanged,
    /// Destinazione cifrata vuota (svuotata o mai preparata): va
    /// configurata di nuovo, con la password.
    NeedsSetup,
    /// Un segreto della destinazione non è nel portachiavi (cancellato, o
    /// portachiavi non disponibile).
    SecretMissing,
    /// Password della copia cifrata sbagliata.
    WrongPassword,
    /// Spazio insufficiente nella cartella del ripristino.
    NoSpace,
    /// La copia sulla destinazione non è cifrata, ma lo si aspettava
    /// (cifratura richiesta, o chiave fissata in locale).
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

/// L'errore dice che la destinazione non risponde più (disco scollegato,
/// rete caduta).
pub fn is_unreachable(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<BackupError>(), Some(BackupError::Unreachable))
}

/// Codice per l'interfaccia di un errore del giro: quello di
/// [`BackupError`] se c'è, altrimenti il testo dell'errore.
pub fn error_code(e: &anyhow::Error) -> String {
    match e.downcast_ref::<BackupError>() {
        Some(b) => b.code().to_string(),
        None => format!("{e:#}"),
    }
}

/// Nome nello specchio dell'originale (vedi [`Layout::blob_name`]).
#[cfg(test)]
fn original_name(hash: &str) -> String {
    format!("originals/{}/{hash}", &hash[..2])
}

/// Hash dell'originale dal suo nome nella copia.
fn original_hash(name: &str) -> Option<&str> {
    let h = name.strip_prefix("originals/")?.get(3..)?;
    is_valid_hash(h).then_some(h)
}

/// Stampo di un originale: se cambia (ricompressione, riparazione) va
/// ricopiato anche se l'hash è lo stesso.
fn original_stamp(codec: &str, stored: u64) -> String {
    format!("{codec}:{stored}")
}

/// Originale da copiare, dalla copia del catalogo fatta all'inizio del giro.
struct Blob {
    hash: String,
    codec: String,
    stored_size: u64,
}

/// Originali nella copia del catalogo, dai più recenti.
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
            "copia di sicurezza: {} originali con hash non valido nel catalogo, saltati",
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
    let m: serde_json::Value =
        serde_json::from_slice(&buf).map_err(|_| BackupError::BadMarker)?;
    if m.get("format").and_then(|f| f.as_u64()).unwrap_or(0) > FORMAT as u64 {
        return Err(BackupError::TooNew.into());
    }
    let m: Marker = serde_json::from_value(m).map_err(|_| BackupError::BadMarker)?;
    if m.kind != "mirror" {
        return Err(BackupError::BadMarker.into());
    }
    Ok(Some(m))
}

/// Una copia aperta come libreria (marcatore "staccata", anche accanto a
/// quello vecchio non rinominato) non si tocca più.
pub(crate) fn ensure_not_detached(remote: &dyn Remote) -> Result<()> {
    if remote.stat(MARKER_DETACHED)?.is_some() {
        return Err(BackupError::Detached.into());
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

/// Sorgente locale di una copia: si ferma se il giro viene annullato (anche
/// a metà di un file grande) e ricorda se l'errore è suo, cioè della
/// lettura locale e non della destinazione.
struct Source<'a, R> {
    inner: R,
    cancel: &'a AtomicBool,
    failed: bool,
    /// Byte letti e loro BLAKE3: servono quando sulla destinazione va
    /// altro (contenuto cifrato) e l'impronta di ciò che si invia non dice
    /// più se si è letto l'originale giusto.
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

    /// Byte letti e loro BLAKE3 (solo con [`Source::hashing`]).
    fn plain(&self) -> Option<(u64, String)> {
        let h = self.hasher.as_ref()?;
        Some((self.read, h.finalize().to_hex().to_string()))
    }
}

impl<R: Read> Read for Source<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("copia annullata"));
        }
        let n = self.inner.read(buf).inspect_err(|_| self.failed = true)?;
        self.read += n as u64;
        if let Some(h) = self.hasher.as_mut() {
            h.update(&buf[..n]);
        }
        Ok(n)
    }
}

/// Copia un file locale sulla destinazione (durevole) e la rilegge.
fn put_verified(
    remote: &dyn Remote,
    name: &str,
    src: &Path,
    cancel: &AtomicBool,
) -> Result<(u64, String)> {
    put_verified_as(remote, &Layout::Mirror, name, src, false, cancel)
}

/// Come [`put_verified`], con i byte del formato della destinazione
/// (cifrati se serve, compressi con zstd se `compress`).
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

/// Rilegge dalla destinazione ciò che si è appena scritto (o se lo fa
/// confermare, vedi [`Remote::verify`]).
fn verify_written(remote: &dyn Remote, name: &str, n: u64, sent: &str) -> Result<()> {
    if !remote.verify(name, n, sent)? {
        // Una copia sbagliata non deve restare al posto di nulla.
        let _ = remote.delete(name);
        bail!("{}: {name}", photocore::tr!(BackupVerifyFailed));
    }
    Ok(())
}

/// Nome dei cataloghi in `backups/` nella copia.
#[cfg(test)]
fn snapshot_name(t: chrono::DateTime<chrono::Utc>) -> String {
    snapshot_name_as(t, ".db")
}

fn snapshot_name_as(t: chrono::DateTime<chrono::Utc>, suffix: &str) -> String {
    format!("library-{}{suffix}", t.format("%Y%m%dT%H%M%SZ"))
}

/// Data di un catalogo conservato dal suo nome, anche quando iCloud Drive lo
/// ha tolto dal disco e resta solo il segnaposto `.library-….db.icloud`, e
/// per i duplicati creati dai conflitti di sincronizzazione (`… 2.db`).
#[cfg(test)]
fn parse_snapshot_name(n: &str) -> Option<i64> {
    parse_snapshot_as(n, ".db")
}

/// Come [`parse_snapshot_name`], per l'estensione del formato (vedi
/// [`Layout::snapshot_suffix`]).
fn parse_snapshot_as(n: &str, suffix: &str) -> Option<i64> {
    let n = n
        .strip_prefix('.')
        .and_then(|p| p.strip_suffix(".icloud"))
        .unwrap_or(n);
    let s = n.strip_prefix("library-")?.strip_suffix(suffix)?;
    // Duplicato di un conflitto di sincronizzazione (`… 2.db`): stesso giorno.
    let s = match s.rsplit_once(' ') {
        Some((d, k)) if !k.is_empty() && k.bytes().all(|c| c.is_ascii_digit()) => d,
        _ => s,
    };
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .ok()
        .map(|d| d.and_utc().timestamp())
}

/// Cataloghi da eliminare: si tiene il più recente, uno al giorno per 7
/// giorni e uno a settimana per 6 settimane (il più recente di ciascuno).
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
        // Il più recente si tiene sempre (e occupa il posto del suo giorno).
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

/// Nome che ogni file system accetta, anche exFAT, NTFS e le condivisioni
/// SMB: niente `< > " | ? *`, nessuna parte che finisce con punto o spazio,
/// nessun nome riservato di Windows (CON, PRN, AUX, NUL, COM1-9, LPT1-9,
/// anche con estensione).
pub(crate) fn portable_name(name: &str) -> bool {
    name.split('/').all(|p| {
        let base = p.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (base.len() == 4
                && (base.starts_with("COM") || base.starts_with("LPT"))
                && base.as_bytes()[3].is_ascii_digit());
        !p.contains(['<', '>', '"', '|', '?', '*'])
            && !p.ends_with(['.', ' '])
            && !reserved
    })
}

/// L'errore dice che la destinazione rifiuta il nome (e non disco pieno,
/// permessi o altro, che restano errori veri).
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

/// Copie di lavoro degli editor esterni.
struct Edits {
    /// (nome nella copia, percorso, stampo).
    files: Vec<(String, PathBuf, String)>,
    /// File che non si possono copiare (nome non UTF-8 o con caratteri che
    /// la copia non accetta, come `:`, o rifiutato dalla destinazione: vedi
    /// [`portable_name`]). Non rendono la copia incompleta: un
    /// nome così resterebbe tale per sempre, e il giro non risulterebbe mai
    /// aggiornato. Restano nel registro e proteggono le eliminazioni.
    skipped: u64,
    /// Cartelle o file non letti: l'elenco può essere incompleto, e quel
    /// che manca non va trattato come eliminato.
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
        // Un nome che la copia non può rappresentare non si accorcia (due
        // file finirebbero sullo stesso nome): si salta e lo si conta.
        if !utf8 || parts.is_empty() || crate::remote::check_rel(&name).is_err() {
            log::warn!("copia di lavoro con un nome non copiabile: {}", e.display());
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

/// File sotto `root` e se qualche cartella non si è potuta leggere.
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

/// Copia temporanea del catalogo per il giro, tolta alla fine in ogni caso
/// (con gli eventuali file accanto di SQLite).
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

/// Toglie le copie temporanee del catalogo lasciate da un giro interrotto
/// (app chiusa a forza, corrente mancata) per questa destinazione.
fn clean_temp_snapshots(tmp_dir: &Path, dest_id: &str) {
    let Ok(rd) = std::fs::read_dir(tmp_dir) else {
        return;
    };
    let prefix = format!("{dest_id}-");
    for e in rd.flatten() {
        if e.file_name().to_string_lossy().starts_with(&prefix) {
            if let Err(err) = std::fs::remove_file(e.path()) {
                log::warn!("temporaneo della copia non tolto: {err}");
            }
        }
    }
}

/// Originali copiati ma non ancora registrati: diventano "copiati" nello
/// stato solo dopo la barriera di durabilità della destinazione.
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

/// Segnaposto di iCloud Drive per un file tolto dal disco:
/// `originals/ab/hash` → `originals/ab/.hash.icloud`.
fn icloud_placeholder(name: &str) -> Option<String> {
    let (dir, file) = name.rsplit_once('/')?;
    Some(format!("{dir}/.{file}.icloud"))
}

/// Controllo dei file sulla destinazione: gli originali creduti copiati che
/// non ci sono più (o hanno un'altra dimensione) si dimenticano, così il
/// giro li ricopia. Toglie anche i temporanei rimasti da scritture
/// interrotte. Restituisce quanti originali vanno ricopiati.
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
            bail!("copia annullata");
        }
        let dir = format!("{}/{i:02x}", layout.blob_root());
        for (n, size) in remote.list(&dir)? {
            let name = format!("{dir}/{n}");
            if n.starts_with(TEMP_PREFIX) && n.ends_with(".tmp") {
                // Un nome che la destinazione accetta ma noi no (caratteri
                // non validi) non deve fermare il controllo.
                if let Err(e) = remote.delete(&name) {
                    log::warn!("file temporaneo non eliminato ({name}): {e:#}");
                }
                continue;
            }
            present.insert(name, size);
        }
    }
    // iCloud Drive con "Ottimizza spazio" (macOS fino al 13) sostituisce i
    // file tolti dal disco con un segnaposto `.<nome>.icloud`: il file è
    // ancora nel cloud, non va ricaricato.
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
    // Copie di lavoro: poche, si controllano una per una.
    for (n, o) in done.iter().filter(|(n, _)| n.starts_with("edits/")) {
        if cancel.load(Ordering::SeqCst) {
            bail!("copia annullata");
        }
        if let Some(size) = remote.stat(n)? {
            present.insert(n.clone(), size);
        } else if o.missing_since.is_some() {
            // Già tolta dalla libreria e in attesa di eliminazione: non si
            // ricopia.
            present.insert(n.clone(), o.size);
        }
    }
    // Un volume di rete staccato a metà elenco fa sembrare vuote le cartelle
    // rimaste: prima di dimenticare qualcosa, la copia dev'essere ancora lì.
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
            "copia di sicurezza {}: {} originali non più sulla destinazione, si ricopiano",
            dest.name,
            gone.len()
        );
        state.forget_many(&dest.id, &gone)?;
    }
    Ok(gone.len())
}

/// Esegue un giro di copia verso uno specchio (vedi [`run_with`]).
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

/// Esegue un giro di copia nel formato `layout`. L'esito è registrato nello
/// stato della destinazione (vedi [`RunEnd`]) oltre che restituito.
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
    // Lo stato più recente della destinazione (chi chiama può averne uno
    // vecchio): decide il giro breve e il controllo della copia sparita.
    let fresh = state.destination(&dest.id)?;
    let dest = fresh.as_ref().unwrap_or(dest);
    let run_id = state.run_started(&dest.id)?;
    let mut rep = Report::default();
    let res = run_inner(lib, state, dest, layout, remote, opts, cancel, on, &mut rep);
    // Un errore dovuto all'annullamento (anche a metà di un file) è un
    // annullamento.
    let res = match res {
        Err(e) if cancel.load(Ordering::SeqCst) => {
            log::info!("copia di sicurezza {}: annullata ({e:#})", dest.name);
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
        log::warn!("stato della copia non aggiornato: {e:#}");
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
    // Prima di ogni copia: una modifica successiva fa rifare il catalogo
    // al prossimo giro.
    let mark = lib.catalog_mark();

    // 1. La destinazione è nostra? Una copia aperta come libreria (marcatore
    // "staccata", anche accanto a quello vecchio non rinominato) non si
    // tocca più.
    layout.ensure_not_detached(remote)?;
    let marker = layout.read_head(remote)?;
    // Nostra: stesso `writer`, stessa destinazione, e numero del marcatore
    // uguale all'ultimo scritto da qui (o a quello prima, se l'ultima
    // scrittura non è riuscita). Più avanti: ci ha scritto una copia della
    // libreria, che ha lo stesso `writer`. Senza numeri (versioni
    // precedenti) vale solo il resto.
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
            // Mai scrivere in una cartella che semplicemente esiste.
            if !remote.is_empty()? {
                return Err(BackupError::NotEmpty.into());
            }
            // Una copia che c'era e ora manca: forse è un disco non
            // collegato, con al suo posto una cartella vuota (punto di
            // montaggio). Ricopiare tutto lì riempirebbe il disco sbagliato.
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
            // Subentro confermato: lo stato locale non vale per questa copia.
            log::info!(
                "copia di sicurezza: subentro a {} ({})",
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

    // 2. Una volta al giorno: i file creduti copiati ci sono ancora? Anche
    // per una copia non completa (un originale rovinato la lascia tale per
    // sempre): i file persi altrove non devono restare inosservati.
    let mut drifted = 0;
    if ours && dest.checked_at.is_none_or(|t| now() - t >= CHECK_EVERY_SECS) {
        drifted = check_destination(state, dest, layout, remote, cancel)?;
        state.set_checked(&dest.id, now())?;
    }

    // 3. Giro breve: catalogo uguale a quello già copiato, copia completa.
    let quick = drifted == 0
        && ours_and_complete
        && !opts.take_over
        && !opts.restart
        && !opts.confirm_deletes
        && dest.pending_deletes == 0
        && dest.remaining == Some(0)
        && dest.catalog_mark.as_deref() == Some(mark.as_str())
        // Senza catalogo la copia non si apre: se manca si rifà.
        && layout.catalog_present(remote, marker.as_ref())?;
    rep.quick = quick;

    // Nel repository il catalogo e l'indice dell'ultimo giro restano
    // validi finché un giro non ne scrive di nuovi.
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
    // Il numero si registra prima di scrivere il marcatore: se la scrittura
    // non riesce, il marcatore resta indietro di uno (vedi `is_ours`).
    let write_marker = |m: &mut Marker| -> Result<()> {
        // La copia può essere stata aperta come libreria durante il giro:
        // da quel momento non si tocca più.
        layout.ensure_not_detached(remote)?;
        m.seq = m.seq.checked_add(1).context("numero del marcatore")?;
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

        // 4. Copia coerente del catalogo, con controllo di integrità.
        on(&Progress {
            phase: Phase::Snapshot,
            done: 0,
            total: 0,
            bytes: 0,
        });
        std::fs::create_dir_all(&tmp_dir)?;
        let started = chrono::Utc::now();
        let s = TempSnapshot(tmp_dir.join(format!(
            "{}-{}.db",
            dest.id,
            started.timestamp_millis()
        )));
        lib.snapshot_catalog(&s.0)?;
        if library_id_of(&s.0)? != library_id {
            return Err(BackupError::LibraryChanged.into());
        }

        // Gli originali citati da questo catalogo non sono spariti: il segno
        // si toglie prima che il catalogo arrivi in `backups/`, così nessun
        // catalogo conservato cita un originale ancora segnato da prima
        // (anche se il giro poi si interrompe).
        blobs = snapshot_blobs(&s.0)?;
        done = state.objects(&dest.id)?;
        let back: Vec<String> = blobs
            .iter()
            .map(|b| layout.blob_name(&b.hash))
            .filter(|n| done.get(n).is_some_and(|o| o.missing_since.is_some()))
            .collect();
        state.set_missing(&dest.id, &back, None)?;

        // 5. Un catalogo al giorno in `backups/`, subito sulla destinazione.
        // Nel repository il catalogo di ogni giro (compresso, cifrato se
        // serve) va in `catalog/`: è l'unico, non c'è un `library.db`.
        let dir = layout.snapshot_dir();
        let suffix = layout.snapshot_suffix();
        let newest = if layout.is_mirror() {
            remote
                .list(dir)?
                .iter()
                .filter_map(|(n, _)| parse_snapshot_as(n, suffix))
                // Un nome con una data futura (orologio sbagliato, file
                // messo a mano) non deve fermare per sempre i cataloghi
                // giornalieri.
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

        // 6. Originali da copiare.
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
                    // Errore della destinazione: quel che è già scritto si
                    // registra se la barriera riesce, il resto si adotta
                    // al prossimo giro.
                    if let Err(f) = batch.flush(state, dest, remote) {
                        log::warn!("barriera dopo un errore non riuscita: {f:#}");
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
                    log::warn!("originale non copiato {}: {msg}", b.hash);
                    rep.failed += 1;
                }
            }
            if batch.full() {
                batch.flush(state, dest, remote)?;
            }
        }
        batch.flush(state, dest, remote)?;
        if !damaged.is_empty() {
            // Come la verifica della libreria: l'interfaccia li mostra.
            if let Err(e) = lib.db().record_verify(&damaged, &[], now()) {
                log::warn!("originali rovinati non registrati: {e:#}");
            }
        }
    }

    // 7. Copie di lavoro degli editor esterni.
    let mut edits = edit_files(lib);
    // Copie di lavoro non tutte leggibili: la copia non è completa.
    if edits.partial {
        rep.failed += 1;
    }
    // (percorso nella libreria `edits/…`, nome sulla destinazione, file, stampo)
    let edit_names: Vec<(&String, String, &PathBuf, &String)> = edits
        .files
        .iter()
        .map(|(rel, path, stamp)| (rel, layout.edit_name(rel), path, stamp))
        .collect();
    let todo_edits: Vec<_> = edit_names
        .iter()
        .filter(|(_, n, _, stamp)| done.get(n).and_then(|o| o.stamp.as_deref()) != Some(stamp.as_str()))
        .collect();
    let mut refused_names = 0;
    let mut edits_written = 0u64;
    // Giro breve nel repository: le copie di lavoro segnate come fatte
    // devono arrivare anche nell'indice. Se il giro si ferma prima, il
    // segno del catalogo tolto fa sì che il prossimo giro sia completo (e
    // scriva indice e manifesto); si rimette dopo il manifesto.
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
            // Una copia di lavoro può sparire mentre si copia (l'editor la
            // riscrive): si riprova al prossimo giro senza contarla.
            Err(e) if !path.exists() => log::info!("copia di lavoro sparita: {e:#}"),
            // Destinazione sparita: il giro si ferma.
            Err(e) if remote.probe().is_err() => return Err(e),
            // Nome che questa destinazione non accetta (exFAT, NTFS, SMB:
            // `? * " < > |`, punto o spazio finale, CON, NUL…): resterebbe
            // tale per sempre, come i nomi non copiabili (vedi `Edits`).
            Err(e) if !portable_name(rel) && is_name_refused(&e) => {
                log::warn!("copia di lavoro con un nome rifiutato dalla destinazione {name}: {e:#}");
                refused_names += 1;
            }
            // Errore su questo file soltanto (bloccato da un editor): gli
            // altri vanno avanti.
            Err(e) => {
                log::warn!("copia di lavoro non copiata {name}: {e:#}");
                rep.failed += 1;
            }
        }
    }
    edits.skipped += refused_names;
    let live_edits: Vec<String> = edit_names.into_iter().map(|(_, n, _, _)| n).collect();

    // 8. Chiusura: catalogo e marcatore per ultimi (solo se il catalogo è
    // stato copiato in questo giro).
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
        // Solo una copia completa permette il giro breve la prossima volta.
        state.set_catalog_mark(&dest.id, marker.complete.then_some(mark.as_str()))?;
    }
    drop(snap);

    // 9. Eliminazioni (mai con originali rovinati in questo giro).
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
            // Elenco delle copie di lavoro incompleto: nessuna si considera
            // eliminata in questo giro.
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
            // Il giro breve guarda solo gli originali già segnati: senza
            // questo, quelli spariti in questo giro non verrebbero mai
            // segnati finché il catalogo non cambia.
            if let Err(e2) = state.set_catalog_mark(&dest.id, None) {
                log::warn!("segno del catalogo non azzerato: {e2:#}");
            }
            return Err(e);
        }
    }

    // Nel repository l'indice dice al ripristino dove sono le copie di
    // lavoro, che si riscrivono sempre con lo stesso nome: un giro breve che
    // ne ha copiate, o che ha eliminato qualcosa, scrive indice e manifesto
    // nuovi (altrimenti l'indice avrebbe impronte vecchie).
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
            // Il prossimo giro è completo e riscrive l'indice.
            if let Err(e2) = state.set_catalog_mark(&dest.id, None) {
                log::warn!("segno del catalogo non azzerato: {e2:#}");
            }
            return Err(e);
        }
    }
    if quick && !layout.is_mirror() && had_edits && marker.complete {
        state.set_catalog_mark(&dest.id, Some(mark.as_str()))?;
    }

    // 10. Conservazione dei cataloghi nella copia.
    if wrote_snapshot {
        let dir = layout.snapshot_dir();
        let names: Vec<String> = remote
            .list(dir)?
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        // Mai il catalogo a cui rimanda il manifesto appena scritto (un
        // catalogo con una data più avanti nello stesso giorno, per
        // l'orologio spostato o un altro computer, lo farebbe scegliere).
        let current = marker.catalog.as_deref().and_then(|c| c.strip_prefix(&format!("{dir}/")));
        for n in snapshots_to_prune_as(&names, now(), layout.snapshot_suffix())
            .into_iter()
            .filter(|n| Some(n.as_str()) != current)
        {
            // La copia è già completa: un catalogo vecchio rimasto non la
            // rende fallita, ci si riprova al prossimo catalogo.
            if let Err(e) = remote.delete(&format!("{dir}/{n}")) {
                log::warn!("catalogo vecchio non eliminato ({n}): {e:#}");
            }
        }
    }
    if !layout.is_mirror() {
        prune_indexes(layout, remote, marker.index.as_deref());
    }
    Ok(Outcome::Complete(rep.clone()))
}

/// Oggetto nell'indice di un repository.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexEntry {
    /// Nome sulla destinazione.
    pub name: String,
    /// Hash dell'originale o percorso della copia di lavoro (`edits/…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain: Option<String>,
    /// Byte sulla destinazione e loro BLAKE3.
    pub size: u64,
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_since: Option<i64>,
}

/// Indice di un repository: cosa c'è sulla destinazione, per il ripristino
/// delle copie di lavoro (i cui nomi non dicono il percorso).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Index {
    pub format: u32,
    pub objects: Vec<IndexEntry>,
}

/// Scrive l'indice degli oggetti copiati: compresso, cifrato se serve, con
/// un nome nuovo (niente si sovrascrive). Restituisce nome e impronta.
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

/// Toglie gli indici vecchi (tenendo i più recenti e quello del manifesto).
/// Un indice che non si elimina resta, senza danni.
fn prune_indexes(layout: &Layout, remote: &dyn Remote, current: Option<&str>) {
    let suffix = layout.index_suffix();
    let mut names: Vec<String> = match remote.list("index") {
        Ok(v) => v
            .into_iter()
            .map(|(n, _)| n)
            .filter(|n| n.ends_with(suffix))
            .collect(),
        Err(e) => {
            log::info!("indici della copia non elencati: {e:#}");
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
            log::info!("indice vecchio non eliminato ({n}): {e:#}");
        }
    }
}

enum Copied {
    Done(u64, String),
    /// Era già sulla destinazione, identico.
    Adopted(u64, String),
    /// Non più nella libreria, o cambiato dopo la copia del catalogo: si
    /// riprende al prossimo giro.
    Skipped,
    Damaged(Damage),
    /// Errore locale su questo originale soltanto: si riprova al prossimo giro.
    Failed(String),
}

/// L'originale è ancora nel catalogo con lo stesso codec e dimensione?
fn still_live(lib: &Library, b: &Blob, codec: Codec) -> Result<bool> {
    Ok(lib.reader().blob_live(&b.hash)? == Some((codec, b.stored_size)))
}

/// Copia un originale. Gli errori della destinazione si restituiscono come
/// errore (il giro si ferma); quelli di questo solo file come `Failed`.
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
    // Controlli e apertura con il blocco dello store: nessuna eliminazione
    // definitiva in mezzo. Poi il blocco si lascia: copiare un video su un
    // NAS lento può durare minuti, e svuotare il cestino o importare non
    // devono aspettarlo. Il file aperto resta leggibile anche se nel
    // frattempo viene eliminato (Unix; su Windows la libreria standard lo
    // apre permettendo l'eliminazione, che avviene alla chiusura).
    let mut file = {
        let _gate = lib.store_read_guard();
        match still_live(lib, b, codec) {
            Ok(true) => {}
            // Eliminato o cambiato dopo la copia del catalogo.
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
        // Il catalogo dice un'altra dimensione: originale troncato o rovinato.
        Ok(m) if m.len() != b.stored_size => return Ok(Copied::Damaged(Damage::Corrupt)),
        Ok(_) => {}
        Err(e) => return fail(&e),
    }
    // Un originale rovinato non si copia. Per i file non compressi l'hash
    // dei byte è l'hash dell'originale: lo si controlla durante la copia
    // (una lettura in meno). Gli altri si decodificano prima.
    if codec != Codec::Raw {
        match lib.store.verify(&b.hash, codec) {
            Ok(true) => {}
            _ if !still_live(lib, b, codec).unwrap_or(true) => return Ok(Copied::Skipped),
            Ok(false) => return Ok(Copied::Damaged(Damage::Corrupt)),
            Err(e) => {
                log::warn!("originale illeggibile {}: {e:#}", b.hash);
                return Ok(Copied::Damaged(Damage::Unreadable));
            }
        }
    }
    let name = layout.blob_name(&b.hash);
    // Già sulla destinazione (copia adottata dopo un subentro o dopo aver
    // perso lo stato locale): si tiene se è identica, senza ricaricarla.
    let existing = remote.stat(&name)?;
    if layout.encrypted() {
        // Cifrata: il contenuto non si confronta senza la password. Il nome
        // viene dalla chiave locale (è proprio questo originale) e la
        // dimensione di un file age dipende quasi solo da quella in chiaro; i byte
        // si controllano con la verifica completa e nel ripristino, dove
        // age e BLAKE3 scoprono qualsiasi alterazione.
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
                Err(_) if cancel.load(Ordering::SeqCst) => bail!("copia annullata"),
                Err(e) => return fail(&format!("{e:#}")),
            }
        };
        // In una cartella sincronizzata dal cloud rileggere riscaricherebbe
        // il file (tutta la libreria, dopo un subentro): basta la
        // dimensione. Rischio accettato: i nomi sono hash del contenuto e li
        // scrive solo PhotoApp, verificandoli subito dopo la scrittura.
        if cloud || remote.read_back(&name)? == (b.stored_size, local.clone()) {
            return Ok(Copied::Adopted(b.stored_size, local));
        }
    }
    if let Err(e) = file.rewind() {
        return fail(&e);
    }
    // Un file con questo nome c'è già ma non coincide. Per i file non
    // compressi l'originale si controlla durante la copia, cioè dopo aver
    // sostituito quello che c'era: qui invece prima, perché un originale
    // rovinato non vada a coprire una copia forse buona.
    if codec == Codec::Raw && existing.is_some() {
        let mut s = Source::new(std::io::BufReader::with_capacity(CHUNK, &file), cancel);
        match crate::remote::pump(&mut s, &mut std::io::sink()) {
            Ok((_, h)) if h == b.hash => {}
            Ok(_) => return Ok(Copied::Damaged(Damage::Corrupt)),
            Err(_) if cancel.load(Ordering::SeqCst) => bail!("copia annullata"),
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
    // Quel che si è letto dall'originale: i byte inviati, o quelli in
    // chiaro se sulla destinazione va il contenuto cifrato.
    let (plain_n, plain_h) = src.plain().unwrap_or((n, sent.clone()));
    if plain_n != b.stored_size || (codec == Codec::Raw && plain_h != b.hash) {
        // Letto qualcosa di diverso dall'originale registrato: la copia non
        // vale e si toglie.
        remote.delete(&name)?;
        return Ok(Copied::Damaged(Damage::Corrupt));
    }
    Ok(Copied::Done(n, sent))
}

/// Originale che c'è ancora sul disco locale (anche se il catalogo non lo
/// cita più, per esempio dopo il ripristino di un catalogo più vecchio): la
/// sua copia non si cancella. Nel repository il nome non dice quale
/// originale è: lo dice lo stato (`plain`), e senza si tiene per prudenza.
fn still_on_disk(lib: &Library, layout: &Layout, name: &str, o: &crate::state::Object) -> bool {
    let hash = match o.plain.as_deref() {
        Some(p) if is_valid_hash(p) => p,
        // Copia di lavoro.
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
    let is_live = |n: &str| {
        live.contains(n) || done.get(n).is_none_or(|o| still_on_disk(lib, layout, n, o))
    };
    let back: Vec<String> = done
        .iter()
        .filter(|(n, o)| o.missing_since.is_some() && is_live(n))
        .map(|(n, _)| n.clone())
        .collect();
    state.set_missing(&dest.id, &back, None)?;
    // Nel giro breve gli originali non segnati non sono nell'elenco (il
    // catalogo non è cambiato): si guardano solo le copie di lavoro.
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
    // I cataloghi conservati in `backups/` possono citare file spariti dopo
    // di loro: un ripristino di quel catalogo li cercherebbe. Si elencano
    // solo quando servono (file da segnare o da eliminare); un elenco che non
    // si legge ferma il giro, come al passo 5.
    let snapshots: Vec<i64> = if newly.is_empty() && !has_expired {
        Vec::new()
    } else {
        remote
            .list(layout.snapshot_dir())?
            .iter()
            .filter_map(|(n, _)| parse_snapshot_as(n, layout.snapshot_suffix()))
            .collect()
    };
    let limit = ((known as f64 * MASS_DELETE_FRACTION) as usize)
        .clamp(MASS_DELETE_MIN, MASS_DELETE_MAX);
    if newly.len() > limit && !opts.confirm_deletes {
        rep.held_deletes = newly.len() as u64;
        state.set_pending_deletes(&dest.id, newly.len() as u64)?;
    } else {
        // Il segno non è mai prima di un catalogo già presente, anche con
        // l'orologio spostato o cataloghi scritti da un altro computer: ogni
        // catalogo che può citare il file ha una data non successiva al segno.
        let mark = snapshots.iter().copied().fold(t, i64::max);
        state.set_missing(&dest.id, &newly, Some(mark))?;
        state.set_pending_deletes(&dest.id, 0)?;
    }
    if !has_expired {
        return Ok(());
    }
    // Si elimina solo ciò che è sparito prima del catalogo conservato più
    // vecchio, che quindi non lo cita. Prudente anche sul catalogo di questo
    // stesso giro, che ha la data d'inizio del giro: l'attesa è di almeno 30
    // giorni e finisce solo quando un catalogo più nuovo è stato scritto e
    // quelli precedenti sono usciti dalla conservazione (di solito 5-7
    // settimane; con la libreria ferma le copie restano). Il passo 5
    // lascia sempre almeno un catalogo: se non ce n'è nessuno valido la
    // destinazione è stata toccata da fuori, e non si elimina nulla.
    let Some(oldest_snapshot) = snapshots.iter().copied().min() else {
        log::warn!("nessun catalogo valido in backups/: eliminazioni rimandate");
        return Ok(());
    };
    for (n, o) in done {
        if is_live(n) {
            continue;
        }
        if o
            .missing_since
            .is_some_and(|s| expired(s) && oldest_snapshot > s)
        {
            // Un file che non si toglie (sola lettura, tenuto aperto da un
            // antivirus) non ferma il giro né lo rende fallito: le copie ci
            // sono tutte. Resta registrato e si riprova al prossimo giro.
            match remote.delete(n) {
                Ok(()) => {
                    state.forget(&dest.id, n)?;
                    rep.deleted += 1;
                }
                // Destinazione sparita: il giro si ferma.
                Err(e) if remote.probe().is_err() => return Err(e),
                Err(e) => log::warn!("copia scaduta non eliminata ({n}): {e:#}"),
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
            .add_destination("folder", "Prova", &serde_json::json!({}), false)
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
            o => panic!("giro non completo: {o:?}"),
        }
    }

    #[test]
    fn mirror_is_an_openable_library_that_verifies() {
        let f = fixture(3);
        let out = f._dir.path().join("Disco");
        std::fs::create_dir_all(&out).unwrap();
        let r = FsRemote::new(out.join("L.photoapp"));
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.uploaded, 3);
        // Un secondo giro non ricopia nulla.
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!((rep.uploaded, rep.remaining), (0, 0));
        // La copia si apre come libreria (staccandosi) e i suoi originali sono integri.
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
        // Staccata: l'originale non ci scrive più sopra, e lo dice.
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
            .insert("altro.txt".into(), b"x".to_vec());
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(BackupError::NotEmpty)));
        assert_eq!(r.names("").len(), 1);
        // Marcatore di un'altra libreria.
        let r = FakeRemote::default();
        let mut m = serde_json::json!({"format": 1, "kind": "mirror", "library_id": "altra",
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
        // Formato più nuovo.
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
        for ok in ["edits/12/IMG 1.tif", "edits/3/console.psd", "edits/1/COM10.tif", "edits/1/a.b.c", "edits/1/COM0x"] {
            assert!(portable_name(ok), "{ok}");
        }
        for bad in ["edits/1/a?.tif", "edits/1/x\"y.tif", "edits/1/fine.", "edits/1/fine ", "edits/1/NUL.tif", "edits/1/com3", "edits/1/Lpt1.txt", "edits/1/a*b", "edits/1/CON.tar.gz", "edits/1/NUL.", "edits/1/AUX .tif"] {
            assert!(!portable_name(bad), "{bad}");
        }
        // Solo un nome rifiutato vale come "non copiabile": disco pieno o
        // permessi negati restano errori.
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
        // Staccata subito dopo la prima scrittura (il marcatore iniziale).
        r.detach_after_puts.store(1, Ordering::SeqCst);
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<BackupError>(),
            Some(BackupError::Detached)
        ));
        let files = r.files.lock().unwrap();
        assert!(!files.contains_key("library.db"), "catalogo non scritto");
        let m: Marker = serde_json::from_slice(&files[MARKER]).unwrap();
        assert!(!m.complete, "marcatore finale non scritto");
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
        // L'ultima scrittura del marcatore non è riuscita: resta nostra.
        f.state.set_marker_seq(&f.dest.id, seq + 1).unwrap();
        complete(go(&f, &r, Options::default()).unwrap());
        // Una copia della cartella della libreria (stesso `writer`) ha
        // scritto dopo: lo stato di qui è rimasto indietro.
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
        // Un'altra installazione scrive sulla stessa copia.
        let mut m: Marker = serde_json::from_slice(&r.files.lock().unwrap()[MARKER]).unwrap();
        m.writer = "altro".into();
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
            "nessuna scrittura senza conferma"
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
        // Dopo il subentro si ricontrolla tutto, senza ricaricare ciò che è già lì.
        assert_eq!((rep.uploaded, rep.adopted), (0, 2));
    }

    #[test]
    fn lost_state_adopts_identical_copies_and_replaces_bad_ones() {
        let f = fixture(3);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        // Stato locale perso; una copia sulla destinazione rovinata (stessa
        // dimensione, contenuto diverso).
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
        // marcatore + catalogo del giro + 2 originali, poi la scrittura si rompe.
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
        photo(&f.src, "nuova.png", 200);
        import::import_folder(&f.lib, &f.src, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let before = r.names("originals/");
        // Nel giro: marcatore (il catalogo del giorno c'è già), poi
        // l'originale nuovo, che arriva rovinato sulla destinazione.
        let p = r.puts.load(Ordering::SeqCst);
        r.corrupt_put_at.store(p + 2, Ordering::SeqCst);
        assert!(go(&f, &r, Options::default()).is_err());
        assert_eq!(
            r.names("originals/"),
            before,
            "nessun originale sbagliato resta"
        );
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.uploaded, 1);
    }

    /// Un originale segnato come sparito e tornato nel catalogo perde il
    /// segno prima che il nuovo catalogo arrivi in `backups/`, anche se il
    /// giro poi si ferma: altrimenti un catalogo conservato lo citerebbe
    /// mentre il vecchio segno ne permette l'eliminazione.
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
        // Catalogo cambiato (giro completo); dopo il marcatore ogni scrittura
        // fallisce, quindi il giro si ferma prima delle eliminazioni.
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
        assert_eq!(parse_snapshot_name("library-20261214T101500Z 2.db"), Some(t));
        assert_eq!(parse_snapshot_name("library-20261214T101500Z x.db"), None);
        assert_eq!(parse_snapshot_name("library-rotto.db"), None);
    }

    /// Un catalogo con una data successiva all'orologio (orologio spostato,
    /// catalogo di un altro computer) può citare il file: il segno di
    /// sparizione non è mai prima di lui.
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
        r.put(&name, &mut &b"catalogo"[..]).unwrap();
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

    /// Elimina definitivamente (passando dal cestino, come nell'app).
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
        // Una foto eliminata definitivamente: segnata, non cancellata.
        let ids = f.lib.reader().library_ids().unwrap();
        purge(&f, &ids[..1]);
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!((rep.deleted, rep.held_deletes), (0, 0));
        assert_eq!(r.names("originals/").len(), 30);
        // Dopo 30 giorni sparisce anche dalla copia.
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
        // Una copia scaduta che non si toglie non fa fallire il giro: resta
        // registrata e si riprova.
        r.fail_deletes.store(true, std::sync::atomic::Ordering::SeqCst);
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
        r.fail_deletes.store(false, std::sync::atomic::Ordering::SeqCst);
        // Un catalogo conservato di prima della sparizione la cita ancora:
        // finché resta, la copia non si elimina.
        let old = format!(
            "backups/{}",
            snapshot_name(chrono::DateTime::from_timestamp(missing - 86_400, 0).unwrap())
        );
        r.put(&old, &mut &b"catalogo"[..]).unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.deleted, 0);
        assert_eq!(r.names("originals/").len(), 30);
        r.delete(&old).unwrap();
        // Nessun catalogo valido in `backups/` (destinazione toccata da
        // fuori): le eliminazioni si rimandano.
        let kept = r.names("backups/");
        for n in &kept {
            r.delete(n).unwrap();
        }
        r.put("backups/library-rotto.db", &mut &b"x"[..]).unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert!(rep.quick, "catalogo invariato: giro breve, senza passo 5");
        assert_eq!(rep.deleted, 0);
        assert_eq!(r.names("originals/").len(), 30);
        r.delete("backups/library-rotto.db").unwrap();
        let fresh = format!("backups/{}", snapshot_name(chrono::Utc::now()));
        r.put(&fresh, &mut &b"catalogo"[..]).unwrap();
        // Elenco dei cataloghi illeggibile: il giro si ferma e niente si
        // elimina; il successivo è completo (quello breve non segnerebbe
        // gli originali spariti) e, con un catalogo conservato più recente
        // della sparizione, elimina.
        r.fail_list.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(go(&f, &r, Options::default()).is_err());
        r.fail_list.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(r.names("originals/").len(), 30);
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert!(!rep.quick);
        assert_eq!(rep.deleted, 1);
        assert_eq!(r.names("originals/").len(), 29);
        // Tante eliminazioni in un giro: niente senza conferma.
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
        assert_eq!(
            r.names("originals/").len(),
            29,
            "segnati, non ancora cancellati"
        );
    }

    #[test]
    fn damaged_originals_are_not_copied_and_block_deletions() {
        let f = fixture(3);
        let r = FakeRemote::default();
        // Un originale rovinato sul disco della libreria.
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
        // Troncato: la dimensione non è più quella del catalogo.
        let b = std::fs::read(&p).unwrap();
        std::fs::write(&p, &b[..b.len() / 2]).unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.damaged, vec![h]);
        assert!(!rep.is_complete());
        let d = f.state.destination(&f.dest.id).unwrap().unwrap();
        assert_eq!((d.last_ok, d.last_error.as_deref(), d.failures), (None, Some("damaged"), 0));
        let m: Marker = serde_json::from_slice(&r.files.lock().unwrap()[MARKER]).unwrap();
        assert!(!m.complete);
    }

    #[test]
    fn a_vanished_copy_is_not_redone_without_confirmation() {
        let f = fixture(2);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        // Al posto della copia, una cartella vuota (disco non collegato e
        // punto di montaggio rimasto).
        r.files.lock().unwrap().clear();
        let puts = r.puts.load(Ordering::SeqCst);
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(BackupError::Missing)), "{err:#}");
        assert_eq!(r.puts.load(Ordering::SeqCst), puts, "niente scritto");
        // Il subentro non vale come "rifai da capo".
        let opts = Options {
            take_over: true,
            ..Default::default()
        };
        let err = go(&f, &r, opts).unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(BackupError::Missing)), "{err:#}");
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
        // Un originale tolto dal disco da iCloud: resta il segnaposto.
        let name = {
            let files = r.files.lock().unwrap();
            files.keys().find(|n| n.starts_with("originals/")).unwrap().clone()
        };
        {
            let mut files = r.files.lock().unwrap();
            files.remove(&name);
            files.insert(icloud_placeholder(&name).unwrap(), b"x".to_vec());
        }
        f.state.set_checked(&f.dest.id, 0).unwrap();
        let puts = r.puts.load(Ordering::SeqCst);
        complete(go(&f, &r, Options::default()).unwrap());
        assert!(!r.has(&name), "non ricaricato");
        assert!(r.puts.load(Ordering::SeqCst) - puts <= 2, "solo catalogo e marcatore");
    }

    #[test]
    fn a_detached_copy_is_left_alone_even_with_the_old_marker() {
        let f = fixture(1);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        // Copia aperta come libreria: marcatore non rinominato, "staccata"
        // scritto accanto.
        r.files
            .lock()
            .unwrap()
            .insert(MARKER_DETACHED.to_string(), b"{}".to_vec());
        let puts = r.puts.load(Ordering::SeqCst);
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(BackupError::Detached)), "{err:#}");
        assert_eq!(r.puts.load(Ordering::SeqCst), puts, "niente scritto");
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
        assert_eq!(r.puts.load(Ordering::SeqCst), puts, "niente ricaricato");
        assert!(f.state.destination(&f.dest.id).unwrap().unwrap().last_ok.is_some());
        // Una foto nuova: giro completo, con il solo originale nuovo.
        photo(&f.src, "nuova.png", 90);
        import::import_folder(&f.lib, &f.src, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert!(!rep.quick);
        assert_eq!(rep.uploaded, 1);
        // Copie fatte in blocchi, con la barriera prima di registrarle.
        assert!(r.barriers.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn files_lost_on_the_destination_are_copied_again() {
        let f = fixture(3);
        let r = FakeRemote::default();
        complete(go(&f, &r, Options::default()).unwrap());
        let lost = r.names("originals/")[0].clone();
        r.files.lock().unwrap().remove(&lost);
        // Il controllo si fa una volta al giorno.
        f.state.set_checked(&f.dest.id, now() - CHECK_EVERY_SECS - 1).unwrap();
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
        // Il catalogo non cita più un originale (ripristino di un catalogo
        // più vecchio), ma il file è ancora sul disco.
        let (h, _) = f.lib.reader().blobs().unwrap()[0].clone();
        f.lib
            .db()
            .execute_raw(&format!(
                "DELETE FROM assets WHERE hash='{h}'; "
            ))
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
        let root = dir.path().join("Copia.photoapp");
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
        // Annullare non è un errore della destinazione.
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
        // Due al giorno per 60 giorni.
        for d in 0..60 {
            names.push(mk(now - d * day));
            names.push(mk(now - d * day - 3600));
        }
        names.push("altro.txt".into());
        let pruned = snapshots_to_prune(&names, now);
        let kept: Vec<_> = names
            .iter()
            .filter(|n| !pruned.contains(n) && n.ends_with(".db"))
            .collect();
        // Il più recente, uno al giorno per 7 giorni, uno a settimana fino a 6 settimane.
        assert!(kept.contains(&&mk(now)));
        assert!(kept.len() >= 7 && kept.len() <= 7 + 7 + 1, "{}", kept.len());
        assert!(!pruned.contains(&"altro.txt".to_string()));
        assert!(pruned.contains(&mk(now - 59 * day)));
        // Due nello stesso giorno: resta solo il più recente.
        let same = vec![mk(now - 3600), mk(now - 3660)];
        assert_eq!(snapshots_to_prune(&same, now), vec![mk(now - 3660)]);
    }

    // --- Formato repository (S3, cartella cifrata) ---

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

    /// Hash degli originali della libreria di prova.
    fn hashes(f: &Fixture) -> Vec<String> {
        let db = f.lib.reader();
        db.library_ids()
            .unwrap()
            .into_iter()
            .map(|id| db.asset_hash(id).unwrap().unwrap())
            .collect()
    }

    /// Repository cifrato con la sua identità (la chiave di recupero).
    fn encrypted() -> (Layout, age::x25519::Identity) {
        let (k, id) = crate::crypto::Keys::generate();
        (Layout::Repository(Some(k)), id)
    }

    /// Prepara la destinazione cifrata come fa la configurazione.
    fn init(f: &Fixture, l: &Layout, id: &age::x25519::Identity, r: &dyn Remote) {
        let Layout::Repository(Some(k)) = l else {
            panic!("non cifrato")
        };
        let pw = age::secrecy::SecretString::from("una password lunga".to_string());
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
        // Ogni originale si ritrova dal suo hash (con la chiave), il nome non
        // lo dice, e i byte decifrati sono quelli memorizzati.
        for h in hashes(&f) {
            let name = l.blob_name(&h);
            assert!(!name.contains(&h));
            let data = r.files.lock().unwrap()[&name].clone();
            assert_eq!(
                decrypt_all(&data, &id),
                std::fs::read(f.lib.store.path_for(&h)).unwrap()
            );
        }
        // Manifesto autenticato che rimanda a catalogo e indice, con le loro
        // impronte.
        let head = l.read_head(&r).unwrap().unwrap();
        assert!(head.complete && head.mac.is_some());
        let cat = head.catalog.clone().unwrap();
        let cat_bytes = r.files.lock().unwrap()[&cat].clone();
        assert_eq!(head.catalog_hash.as_deref(), Some(blake3::hash(&cat_bytes).to_hex().as_str()));
        let db = zstd::decode_all(&decrypt_all(&cat_bytes, &id)[..]).unwrap();
        assert!(db.starts_with(b"SQLite format 3"));
        let idx = head.index.clone().unwrap();
        let idx_bytes = r.files.lock().unwrap()[&idx].clone();
        let index: Index =
            serde_json::from_slice(&zstd::decode_all(&decrypt_all(&idx_bytes, &id)[..]).unwrap())
                .unwrap();
        assert_eq!(index.objects.len(), 3);
        assert!(index.objects.iter().all(|o| o.plain.as_deref().is_some_and(is_valid_hash)));
        // Un altro giro senza cambiamenti è breve e non scrive nulla.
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
        assert!(r.names("").is_empty(), "niente scritto");
    }

    #[test]
    fn a_tampered_manifest_or_another_key_stops_the_run() {
        let f = fixture(2);
        let r = FakeRemote::default();
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        // Chi scrive sulla destinazione senza la chiave non può far passare
        // un manifesto suo.
        let m = r.names("manifest/").pop().unwrap();
        let mut data = r.files.lock().unwrap()[&m].clone();
        let text = String::from_utf8(data.clone()).unwrap().replace("\"complete\": true", "\"complete\": false");
        assert_ne!(text.as_bytes(), &data[..]);
        data = text.into_bytes();
        r.files.lock().unwrap().insert(m.clone(), data);
        let err = go_as(&f, &l, &r, Options::default()).unwrap_err();
        assert_eq!(error_code(&err), "bad_marker");
        // Un'altra chiave (o nessuna) per la stessa destinazione: non si scrive.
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
        // Stato locale perso: il manifesto è ancora nostro, gli oggetti si
        // riconoscono dal nome (che viene dalla chiave locale).
        f.state.forget_all(&f.dest.id).unwrap();
        let blobs_before = r.names("blobs/");
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!((rep.uploaded, rep.adopted), (0, 3));
        assert_eq!(r.names("blobs/"), blobs_before);
        // Un oggetto troncato non si adotta: si ricarica.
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
        // Scaduto, ma un catalogo conservato più vecchio del segno può
        // citarlo: resta.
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
        // Tolto quel catalogo, tutti sono successivi al segno: si elimina.
        r.files.lock().unwrap().remove(&older);
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!(rep.deleted, 1);
        assert_eq!(r.names("blobs/").len(), 5);
    }

    #[test]
    fn repository_on_disk_and_unencrypted_repository() {
        let f = fixture(2);
        let out = f._dir.path().join("Disco");
        std::fs::create_dir_all(&out).unwrap();
        // Cartella cifrata.
        let r = FsRemote::new(out.join("cifrata"));
        let (l, id) = encrypted();
        init(&f, &l, &id, &r);
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert!(out.join("cifrata").join(crate::layout::REPOSITORY).is_file());
        // Non cifrato (scelta esplicita): i blob sono i byte memorizzati.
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
        let Some(r) = crate::s3::test_remote("motore") else {
            eprintln!("S3 di prova non configurato: test saltato");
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
        // Stato perso: tutto si riconosce senza ricaricare.
        f.state.forget_all(&f.dest.id).unwrap();
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert_eq!((rep.uploaded, rep.adopted), (0, 4));
        // Ripristino da S3 in una cartella nuova.
        let target = f._dir.path().join("Ripristino");
        let rep = restore_into(&r, &password(), &target);
        assert_eq!((rep.originals, rep.failed.len()), (4, 0));
        assert_restored(&f, &target);
    }

    // --- Ripristino ---

    fn password() -> crate::restore::Credential {
        crate::restore::Credential::Password(age::secrecy::SecretString::from(
            "una password lunga".to_string(),
        ))
    }

    fn restore_into(r: &dyn Remote, c: &crate::restore::Credential, target: &Path) -> crate::restore::Report {
        let src = crate::restore::open(r, Some(c), None).unwrap();
        crate::restore::restore(r, &src, target, &AtomicBool::new(false), &mut |_| {}).unwrap()
    }

    /// La cartella ripristinata è una libreria con gli stessi originali, byte
    /// per byte, e lo stesso identificativo.
    fn assert_restored(f: &Fixture, target: &Path) {
        assert!(!target.join(crate::restore::WORK_DIR).exists());
        let lib = Library::open(target).unwrap();
        assert_eq!(lib.reader().library_id().unwrap(), f.lib.reader().library_id().unwrap());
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
        // Password o chiave sbagliate: niente.
        let wrong = crate::restore::Credential::Password(age::secrecy::SecretString::from(
            "un'altra password".to_string(),
        ));
        assert_eq!(error_code(&crate::restore::open(&r, Some(&wrong), None).err().unwrap()), "wrong_password");
        assert_eq!(error_code(&crate::restore::open(&r, None, None).err().unwrap()), "wrong_password");
        let (_, other) = crate::crypto::Keys::generate();
        let other = crate::connect::recovery_file(&other, "x");
        let other = crate::restore::Credential::RecoveryKey(other);
        assert_eq!(error_code(&crate::restore::open(&r, Some(&other), None).err().unwrap()), "wrong_password");
        // Destinazione configurata: la copia deve dichiarare la chiave fissata.
        let (stranger, _) = crate::crypto::Keys::generate();
        assert_eq!(
            error_code(&crate::restore::open(&r, Some(&password()), Some(&stranger.recipient())).err().unwrap()),
            "key_changed"
        );
        let Layout::Repository(Some(k)) = &l else { unreachable!() };
        assert!(crate::restore::open(&r, Some(&password()), Some(&k.recipient())).is_ok());
        // Con la password.
        let t1 = f._dir.path().join("R1");
        let rep = restore_into(&r, &password(), &t1);
        assert_eq!((rep.originals, rep.missing, rep.failed.len()), (3, 0, 0));
        assert!(rep.bytes > 0 && !rep.cancelled);
        assert_restored(&f, &t1);
        // Con il file della chiave di recupero, così come è stato salvato.
        let t2 = f._dir.path().join("R2");
        let key = crate::restore::Credential::RecoveryKey(crate::connect::recovery_file(&id, "Prova"));
        restore_into(&r, &key, &t2);
        assert_restored(&f, &t2);
        // Mai dentro una cartella con altri file, né sopra una libreria.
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
        // Annullato dopo il primo originale.
        let cancel = AtomicBool::new(false);
        let rep = crate::restore::restore(&r, &src, &target, &cancel, &mut |p| {
            if p.phase == crate::restore::Phase::Originals && p.done == 1 {
                cancel.store(true, Ordering::SeqCst);
            }
        })
        .unwrap();
        assert!(rep.cancelled);
        assert!(target.join(crate::restore::WORK_DIR).exists());
        // Un originale alterato sulla destinazione: non si scrive, gli altri sì.
        let bad = l.blob_name(&hashes(&f)[3]);
        r.files.lock().unwrap().get_mut(&bad).unwrap()[200] ^= 1;
        let puts = r.puts.load(Ordering::SeqCst);
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(rep.failed, vec![hashes(&f)[3].clone()]);
        assert_eq!(rep.originals, 3);
        // Il ripristino non scrive mai sulla destinazione.
        assert_eq!(r.puts.load(Ordering::SeqCst), puts);
        // Resta da riprendere; con la copia sistemata si finisce.
        assert!(target.join(crate::restore::WORK_DIR).exists());
        r.files.lock().unwrap().get_mut(&bad).unwrap()[200] ^= 1;
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {}).unwrap();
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
        assert!(crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {}).is_err());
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
        std::fs::write(edits.join("a.tif"), b"prima versione").unwrap();
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        // L'editor riscrive la copia di lavoro: il catalogo non cambia, il
        // giro è breve.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(edits.join("a.tif"), b"seconda versione, piu lunga").unwrap();
        std::fs::write(edits.join("b.tif"), b"nuova").unwrap();
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert!(rep.quick);
        let target = f._dir.path().join("R");
        let rep = restore_into(&r, &password(), &target);
        assert!(rep.failed.is_empty(), "{:?}", rep.failed);
        assert_eq!(rep.edits, 2);
        assert_eq!(std::fs::read(target.join("edits").join("a.tif")).unwrap(), b"seconda versione, piu lunga");
        assert_eq!(std::fs::read(target.join("edits").join("b.tif")).unwrap(), b"nuova");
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
        std::fs::write(edits.join("a.tif"), b"prima").unwrap();
        complete(go_as(&f, &l, &r, Options::default()).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(edits.join("a.tif"), b"seconda versione").unwrap();
        // La copia di lavoro arriva, l'indice no.
        r.fail_after_puts.store(r.puts.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
        assert!(go_as(&f, &l, &r, Options::default()).is_err());
        r.fail_after_puts.store(0, Ordering::SeqCst);
        let rep = complete(go_as(&f, &l, &r, Options::default()).unwrap());
        assert!(!rep.quick, "dopo un indice non scritto il giro è completo");
        let target = f._dir.path().join("R");
        let rep = restore_into(&r, &password(), &target);
        assert!(rep.failed.is_empty(), "{:?}", rep.failed);
        assert_eq!(std::fs::read(target.join("edits").join("a.tif")).unwrap(), b"seconda versione");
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
        // Primo tentativo annullato dopo il catalogo e gli originali: la
        // ripresa trova i file al loro posto e li verifica.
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
            // Eseguito come root: i permessi non fermano la lettura.
            return;
        }
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {}).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(rep.failed, vec![h.clone()]);
        assert!(path.exists(), "un file illeggibile non si cancella");
        // Byte sbagliati invece sì: al tentativo dopo si riscarica.
        std::fs::write(&path, vec![0u8; std::fs::metadata(&path).unwrap().len() as usize]).unwrap();
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(rep.failed, vec![h.clone()]);
        assert!(!path.exists());
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {}).unwrap();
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
        // La destinazione sparisce dopo il catalogo: il ripristino si ferma
        // invece di far fallire gli originali uno a uno.
        let err = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |p| {
            if p.phase == crate::restore::Phase::Originals {
                r.offline.store(true, Ordering::SeqCst);
            }
        })
        .unwrap_err();
        assert_eq!(error_code(&err), "unreachable");
        // Tornata, si riprende nella stessa cartella.
        r.offline.store(false, Ordering::SeqCst);
        let rep = crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {}).unwrap();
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
        // Con una password, o con una chiave fissata in locale, una copia
        // non cifrata si rifiuta (qualcuno può aver tolto la chiave).
        assert_eq!(error_code(&crate::restore::open(&r, Some(&password()), None).err().unwrap()), "not_encrypted");
        let (k, _) = crate::crypto::Keys::generate();
        assert_eq!(error_code(&crate::restore::open(&r, None, Some(&k.recipient())).err().unwrap()), "not_encrypted");
        let src = crate::restore::open(&r, None, None).unwrap();
        assert!(!src.summary().encrypted);
        let target = f._dir.path().join("R");
        crate::restore::restore(&r, &src, &target, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_restored(&f, &target);
    }
}
