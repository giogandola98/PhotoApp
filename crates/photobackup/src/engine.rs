//! Un giro di copia di sicurezza verso una destinazione.
//!
//! Formato "specchio" (cartella non cifrata): la destinazione è una libreria
//! apribile, `<Nome>.photoapp/` con
//! - `originals/ab/<hash>`: i byte memorizzati, identici a quelli locali;
//! - `library.db`: catalogo, sostituito solo alla fine di un giro completo;
//! - `backups/library-<UTC>.db`: catalogo di ogni giro (conservazione a scalare);
//! - `edits/`: copie di lavoro degli editor esterni;
//! - `photoapp-backup.json`: il marcatore.
//!
//! Regole di sicurezza:
//! - si scrive solo in una cartella vuota o con il marcatore di questa
//!   libreria e di questa installazione (subentrare va chiesto);
//! - ogni originale si verifica prima di copiarlo (un file rovinato non va a
//!   sostituire nulla) e si rilegge dopo averlo scritto;
//! - un originale che non è più nella libreria si cancella dalla copia solo
//!   dopo 30 giorni, mai in un giro con originali rovinati, e mai troppi in
//!   una volta senza conferma.

use crate::remote::Remote;
use crate::state::{now, Destination, State};
use anyhow::{bail, Context, Result};
use photocore::store::{is_valid_hash, Codec, Damage};
use photocore::Library;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Nome del marcatore nella destinazione (lo stesso che una libreria
/// riconosce e "stacca" se la copia viene aperta).
pub const MARKER: &str = photocore::library::BACKUP_MARKER;
/// Versione del formato della copia.
pub const FORMAT: u32 = 1;
/// Dopo quanto un originale tolto dalla libreria sparisce anche dalla copia.
pub const DELETE_AFTER_SECS: i64 = 30 * 86_400;
/// Oltre questa quota (o [`MASS_DELETE_MAX`]) di originali spariti in un
/// solo giro non si segna nulla senza conferma: può essere un catalogo
/// sbagliato, non migliaia di eliminazioni volute.
pub const MASS_DELETE_FRACTION: f64 = 0.05;
pub const MASS_DELETE_MAX: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Marker {
    pub format: u32,
    pub kind: String,
    pub library_id: String,
    pub destination_id: String,
    pub writer: String,
    /// Falso durante un giro: la copia può avere originali più nuovi di
    /// `library.db`, che però resta coerente con sé stesso.
    pub complete: bool,
    pub updated_at: i64,
    pub app_version: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// L'utente ha confermato di subentrare a un'altra installazione che
    /// scriveva su questa destinazione.
    pub take_over: bool,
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
    /// Oggetti eliminati dalla copia in questo giro.
    pub deleted: u64,
    /// Originali spariti dalla libreria in attesa di conferma (troppi).
    pub held_deletes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Complete(Report),
    Cancelled(Report),
    /// Un'altra installazione (o una copia della libreria) scrive qui.
    NeedsTakeOver {
        updated_at: i64,
    },
}

/// Errori che l'interfaccia spiega a parte.
#[derive(Debug)]
pub enum BackupError {
    /// Cartella non vuota e senza marcatore: non è una copia di PhotoApp.
    NotEmpty,
    /// Marcatore di un'altra libreria.
    OtherLibrary,
    /// Formato della copia più nuovo di questa versione.
    TooNew,
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            BackupError::NotEmpty => "not_empty",
            BackupError::OtherLibrary => "other_library",
            BackupError::TooNew => "too_new",
        })
    }
}
impl std::error::Error for BackupError {}

fn original_name(hash: &str) -> String {
    format!("originals/{}/{hash}", &hash[..2])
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
    Ok(v.into_iter().filter(|b| is_valid_hash(&b.hash)).collect())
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

fn read_marker(remote: &dyn Remote) -> Result<Option<Marker>> {
    if remote.stat(MARKER)?.is_none() {
        return Ok(None);
    }
    let mut buf = Vec::new();
    remote.get(MARKER, &mut buf)?;
    let m: serde_json::Value = serde_json::from_slice(&buf).context("marcatore illeggibile")?;
    if m.get("format").and_then(|f| f.as_u64()).unwrap_or(0) > FORMAT as u64 {
        return Err(BackupError::TooNew.into());
    }
    Ok(Some(
        serde_json::from_value(m).context("marcatore illeggibile")?,
    ))
}

fn write_marker(remote: &dyn Remote, m: &Marker) -> Result<()> {
    let data = serde_json::to_vec_pretty(m)?;
    let (_, sent) = remote.put(MARKER, &mut &data[..])?;
    let (_, back) = remote.read_back(MARKER)?;
    if back != sent {
        bail!("{}", photocore::tr!(BackupVerifyFailed));
    }
    Ok(())
}

/// Copia un file locale sulla destinazione e la rilegge.
fn put_verified(remote: &dyn Remote, name: &str, src: &Path) -> Result<(u64, String)> {
    let mut f = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(src)?);
    let (n, sent) = remote.put(name, &mut f)?;
    let (m, back) = remote.read_back(name)?;
    if (m, &back) != (n, &sent) {
        // Una copia sbagliata non deve restare al posto di nulla.
        let _ = remote.delete(name);
        bail!("{}: {name}", photocore::tr!(BackupVerifyFailed));
    }
    Ok((n, sent))
}

/// Nome dei cataloghi in `backups/` nella copia.
fn snapshot_name(t: chrono::DateTime<chrono::Utc>) -> String {
    format!("library-{}.db", t.format("%Y%m%dT%H%M%SZ"))
}

fn parse_snapshot_name(n: &str) -> Option<i64> {
    let s = n.strip_prefix("library-")?.strip_suffix(".db")?;
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .ok()
        .map(|d| d.and_utc().timestamp())
}

/// Cataloghi da eliminare: si tiene il più recente, uno al giorno per 7
/// giorni e uno a settimana per 6 settimane (il più recente di ciascuno).
fn snapshots_to_prune(names: &[String], now: i64) -> Vec<String> {
    let mut dated: Vec<(i64, &String)> = names
        .iter()
        .filter_map(|n| parse_snapshot_name(n).map(|t| (t, n)))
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

/// Copie di lavoro degli editor esterni: (nome nella copia, percorso, stampo).
fn edit_files(lib: &Library) -> Vec<(String, PathBuf, String)> {
    let root = lib.edits_dir();
    let mut out = Vec::new();
    for e in walkdir(&root) {
        let Ok(rel) = e.strip_prefix(&root) else {
            continue;
        };
        let parts: Vec<String> = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str().map(str::to_string))
            .collect();
        if parts.is_empty() || parts.iter().any(|p| p.starts_with('.')) {
            continue;
        }
        let name = format!("edits/{}", parts.join("/"));
        if crate::remote::check_rel(&name).is_err() {
            continue;
        }
        let Ok(md) = std::fs::metadata(&e) else {
            continue;
        };
        let mtime = md
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        out.push((name, e, format!("{}:{mtime}", md.len())));
    }
    out
}

fn walkdir(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => out.push(e.path()),
                _ => {}
            }
        }
    }
    out
}

/// Copia temporanea del catalogo per il giro, tolta alla fine in ogni caso.
struct TempSnapshot(PathBuf);
impl Drop for TempSnapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Esegue un giro di copia. Gli errori sono registrati nello stato della
/// destinazione (ultimo errore, tentativi falliti) oltre che restituiti.
pub fn run(
    lib: &Library,
    state: &State,
    dest: &Destination,
    remote: &dyn Remote,
    opts: Options,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&Progress),
) -> Result<Outcome> {
    let run_id = state.run_started(&dest.id)?;
    let mut rep = Report::default();
    let res = run_inner(lib, state, dest, remote, opts, cancel, on, &mut rep);
    let (err, complete) = match &res {
        Ok(Outcome::Complete(_)) => (None, true),
        Ok(Outcome::Cancelled(_)) => (Some("cancelled".to_string()), false),
        Ok(Outcome::NeedsTakeOver { .. }) => (Some("take_over".to_string()), false),
        Err(e) => (Some(format!("{e:#}")), false),
    };
    // Un giro annullato non conta come errore della destinazione.
    let as_error = err.as_deref().filter(|e| *e != "cancelled");
    if let Err(e) = state.run_ended(
        run_id,
        &dest.id,
        rep.uploaded,
        rep.bytes,
        rep.deleted,
        Some(rep.remaining),
        as_error,
        complete,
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

    // 1. La destinazione è nostra?
    let marker = read_marker(remote)?;
    match &marker {
        None => {
            // Mai scrivere in una cartella che semplicemente esiste.
            let present = remote.list("")?;
            if present.iter().any(|(n, _)| !n.starts_with('.')) {
                return Err(BackupError::NotEmpty.into());
            }
            // Destinazione vuota: quello che si credeva copiato non c'è più.
            state.forget_all(&dest.id)?;
        }
        Some(m) if m.library_id != library_id => return Err(BackupError::OtherLibrary.into()),
        Some(m) if (m.writer != writer || m.destination_id != dest.id) && !opts.take_over => {
            return Ok(Outcome::NeedsTakeOver {
                updated_at: m.updated_at,
            });
        }
        Some(m) if m.writer != writer || m.destination_id != dest.id => {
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
    let mut marker = Marker {
        format: FORMAT,
        kind: "mirror".into(),
        library_id: library_id.clone(),
        destination_id: dest.id.clone(),
        writer,
        complete: false,
        updated_at: now(),
        app_version: env!("CARGO_PKG_VERSION").into(),
    };
    write_marker(remote, &marker)?;

    // 2. Copia coerente del catalogo, con controllo di integrità.
    on(&Progress {
        phase: Phase::Snapshot,
        done: 0,
        total: 0,
        bytes: 0,
    });
    let tmp_dir = lib.root.join("backup").join("tmp");
    std::fs::create_dir_all(&tmp_dir)?;
    let started = chrono::Utc::now();
    let snap = TempSnapshot(tmp_dir.join(format!("{}-{}.db", dest.id, started.timestamp_millis())));
    lib.snapshot_catalog(&snap.0)?;
    if library_id_of(&snap.0)? != library_id {
        bail!("identificativo della libreria cambiato durante la copia");
    }

    // 3. Il catalogo del giro va subito sulla destinazione.
    let snap_name = format!("backups/{}", snapshot_name(started));
    put_verified(remote, &snap_name, &snap.0)?;

    // 4. Originali da copiare.
    let blobs = snapshot_blobs(&snap.0)?;
    let mut done = state.objects(&dest.id)?;
    let todo: Vec<&Blob> = blobs
        .iter()
        .filter(|b| {
            done.get(&original_name(&b.hash))
                .and_then(|o| o.stamp.as_deref())
                != Some(original_stamp(&b.codec, b.stored_size).as_str())
        })
        .collect();
    let total = todo.len() as u64;
    rep.remaining = total;
    let mut damaged: Vec<(String, Damage)> = Vec::new();
    for (i, b) in todo.iter().enumerate() {
        if cancelled() {
            return Ok(Outcome::Cancelled(rep.clone()));
        }
        on(&Progress {
            phase: Phase::Originals,
            done: i as u64,
            total,
            bytes: rep.bytes,
        });
        match copy_original(lib, remote, b, dest.cloud)? {
            Copied::Adopted(n, hash) => {
                let name = original_name(&b.hash);
                let stamp = original_stamp(&b.codec, b.stored_size);
                state.mark_done(&dest.id, &name, n, &hash, Some(&stamp))?;
                rep.adopted += 1;
                rep.remaining -= 1;
            }
            Copied::Done(n, hash) => {
                let name = original_name(&b.hash);
                let stamp = original_stamp(&b.codec, b.stored_size);
                state.mark_done(&dest.id, &name, n, &hash, Some(&stamp))?;
                rep.uploaded += 1;
                rep.bytes += n;
                rep.remaining -= 1;
            }
            Copied::Skipped => {}
            Copied::Damaged(d) => {
                rep.damaged.push(b.hash.clone());
                damaged.push((b.hash.clone(), d));
            }
        }
    }
    if !damaged.is_empty() {
        // Come la verifica della libreria: l'interfaccia li mostra.
        if let Err(e) = lib.db().record_verify(&damaged, &[], now()) {
            log::warn!("originali rovinati non registrati: {e:#}");
        }
    }

    // 5. Copie di lavoro degli editor esterni.
    let edits = edit_files(lib);
    let todo_edits: Vec<_> = edits
        .iter()
        .filter(|(n, _, stamp)| done.get(n).and_then(|o| o.stamp.as_deref()) != Some(stamp))
        .collect();
    for (i, (name, path, stamp)) in todo_edits.iter().enumerate() {
        if cancelled() {
            return Ok(Outcome::Cancelled(rep.clone()));
        }
        on(&Progress {
            phase: Phase::Edits,
            done: i as u64,
            total: todo_edits.len() as u64,
            bytes: rep.bytes,
        });
        match put_verified(remote, name, path) {
            Ok((n, h)) => {
                state.mark_done(&dest.id, name, n, &h, Some(stamp))?;
                rep.bytes += n;
            }
            // Una copia di lavoro può sparire mentre si copia (l'editor la
            // riscrive): si riprova al prossimo giro.
            Err(e) if !path.exists() => log::info!("copia di lavoro sparita: {e:#}"),
            Err(e) => return Err(e),
        }
    }

    // 6. Chiusura: catalogo e marcatore "completo" per ultimi.
    on(&Progress {
        phase: Phase::Finish,
        done: 0,
        total: 0,
        bytes: rep.bytes,
    });
    put_verified(remote, "library.db", &snap.0)?;
    marker.complete = rep.remaining == 0;
    marker.updated_at = now();
    write_marker(remote, &marker)?;

    // 7. Eliminazioni (mai con originali rovinati in questo giro).
    on(&Progress {
        phase: Phase::Cleanup,
        done: 0,
        total: 0,
        bytes: rep.bytes,
    });
    if damaged.is_empty() {
        done = state.objects(&dest.id)?;
        let mut live: HashSet<String> = blobs.iter().map(|b| original_name(&b.hash)).collect();
        live.extend(edits.iter().map(|(n, _, _)| n.clone()));
        apply_deletes(state, dest, remote, &done, &live, blobs.len(), opts, rep)?;
    }

    // 8. Conservazione dei cataloghi nella copia.
    let names: Vec<String> = remote
        .list("backups")?
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for n in snapshots_to_prune(&names, now()) {
        remote.delete(&format!("backups/{n}"))?;
    }
    Ok(Outcome::Complete(rep.clone()))
}

enum Copied {
    Done(u64, String),
    /// Era già sulla destinazione, identico.
    Adopted(u64, String),
    /// Non più nella libreria, o cambiato dopo la copia del catalogo: si
    /// riprende al prossimo giro.
    Skipped,
    Damaged(Damage),
}

fn copy_original(lib: &Library, remote: &dyn Remote, b: &Blob, cloud: bool) -> Result<Copied> {
    // Nessuna eliminazione definitiva cancella l'originale mentre lo si legge.
    let _gate = lib.store_read_guard();
    let path = lib.store.path_for(&b.hash);
    let live_codec = lib.reader().blob_codec(&b.hash)?;
    let Some(live_codec) = live_codec else {
        // Eliminato dopo la copia del catalogo.
        return Ok(Copied::Skipped);
    };
    let codec = Codec::parse(&b.codec)?;
    if live_codec != codec {
        return Ok(Copied::Skipped);
    }
    match std::fs::metadata(&path) {
        Ok(m) if m.len() != b.stored_size => return Ok(Copied::Skipped),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Copied::Damaged(Damage::Unreadable))
        }
        Err(e) => return Err(e.into()),
    }
    // Prima si verifica la sorgente: un originale rovinato non si copia.
    match lib.store.verify(&b.hash, codec) {
        Ok(true) => {}
        Ok(false) => return Ok(Copied::Damaged(Damage::Corrupt)),
        Err(e) => {
            log::warn!("originale illeggibile {}: {e:#}", b.hash);
            return Ok(Copied::Damaged(Damage::Unreadable));
        }
    }
    let name = original_name(&b.hash);
    // Già sulla destinazione (copia adottata dopo un subentro o dopo aver
    // perso lo stato locale): si tiene se è identica, senza ricaricarla.
    if remote.stat(&name)? == Some(b.stored_size) {
        let f = std::fs::File::open(&path)?;
        let (n, local) = crate::remote::pump(
            &mut std::io::BufReader::with_capacity(1 << 20, f),
            &mut std::io::sink(),
        )?;
        // In una cartella sincronizzata dal cloud rileggere riscaricherebbe
        // il file: basta la dimensione (il contenuto è indirizzato per hash).
        if n == b.stored_size && (cloud || remote.read_back(&name)? == (n, local.clone())) {
            return Ok(Copied::Adopted(n, local));
        }
    }
    let (n, h) = put_verified(remote, &name, &path)?;
    if n != b.stored_size {
        // Cambiato tra la verifica e la copia: si rifà al prossimo giro.
        return Ok(Copied::Skipped);
    }
    Ok(Copied::Done(n, h))
}

#[allow(clippy::too_many_arguments)]
fn apply_deletes(
    state: &State,
    dest: &Destination,
    remote: &dyn Remote,
    done: &HashMap<String, crate::state::Object>,
    live: &HashSet<String>,
    library_blobs: usize,
    opts: Options,
    rep: &mut Report,
) -> Result<()> {
    let t = now();
    let back: Vec<String> = done
        .iter()
        .filter(|(n, o)| o.missing_since.is_some() && live.contains(*n))
        .map(|(n, _)| n.clone())
        .collect();
    state.set_missing(&dest.id, &back, None)?;
    let newly: Vec<String> = done
        .iter()
        .filter(|(n, o)| o.missing_since.is_none() && !live.contains(*n))
        .map(|(n, _)| n.clone())
        .collect();
    let limit = ((library_blobs.max(done.len()) as f64 * MASS_DELETE_FRACTION) as usize)
        .clamp(1, MASS_DELETE_MAX);
    if newly.len() > limit && !opts.confirm_deletes {
        rep.held_deletes = newly.len() as u64;
        state.set_pending_deletes(&dest.id, newly.len() as u64)?;
    } else {
        state.set_missing(&dest.id, &newly, Some(t))?;
        state.set_pending_deletes(&dest.id, 0)?;
    }
    for (n, o) in done {
        if live.contains(n) {
            continue;
        }
        if o.missing_since.is_some_and(|s| t - s >= DELETE_AFTER_SECS) {
            remote.delete(n)?;
            state.forget(&dest.id, n)?;
            rep.deleted += 1;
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
        // Staccata: l'originale non ci scrive più sopra.
        let err = go(&f, &r, Options::default()).unwrap_err();
        assert!(
            matches!(err.downcast_ref(), Some(BackupError::NotEmpty)),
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
        // Nel giro: marcatore, catalogo del giro, poi l'originale nuovo, che
        // arriva rovinato sulla destinazione.
        let p = r.puts.load(Ordering::SeqCst);
        r.corrupt_put_at.store(p + 3, Ordering::SeqCst);
        assert!(go(&f, &r, Options::default()).is_err());
        assert_eq!(
            r.names("originals/"),
            before,
            "nessun originale sbagliato resta"
        );
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.uploaded, 1);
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
        f.state
            .set_missing(&f.dest.id, &gone, Some(now() - DELETE_AFTER_SECS - 1))
            .unwrap();
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.deleted, 1);
        assert_eq!(r.names("originals/").len(), 29);
        // Tante eliminazioni in un giro: niente senza conferma.
        let ids = f.lib.reader().library_ids().unwrap();
        purge(&f, &ids[..10]);
        let rep = complete(go(&f, &r, Options::default()).unwrap());
        assert_eq!(rep.held_deletes, 10);
        assert_eq!(
            f.state
                .destination(&f.dest.id)
                .unwrap()
                .unwrap()
                .pending_deletes,
            10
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
}
