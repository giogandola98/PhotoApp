//! Pipeline di import: hash + compressione verificata + metadati + miniatura
//! in parallelo, scrittura nel catalogo a blocchi in transazione.

use crate::tr;
use crate::db::NewAsset;
use crate::library::Library;
use crate::meta::{self, Kind};
use crate::thumbs;
use chrono::TimeZone;
use anyhow::{anyhow, Result};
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
    fn error(&mut self, msg: String) {
        if self.errors.len() < 200 {
            self.errors.push(msg.clone());
        }
        if self.all_errors.len() < 100_000 {
            self.all_errors.push(msg);
        }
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

/// Etichetta del backup del catalogo fatto prima di ogni import (nome dei
/// file su disco: non va cambiata).
pub const BACKUP_BEFORE_IMPORT: &str = "prima-dell-import";

/// Import come transazione sicura: prima un backup del catalogo, alla fine
/// la rilettura degli originali scritti. Se tutto torna il backup si
/// elimina; altrimenti resta (con i nomi dei file da controllare). Se
/// l'import si interrompe con un errore la guardia non viene chiusa e il
/// backup resta comunque.
pub struct ImportGuard {
    backup: Option<PathBuf>,
}

impl ImportGuard {
    pub fn begin(lib: &Library) -> Result<Self> {
        // Un catalogo vuoto non ha nulla da proteggere.
        if lib.reader().is_empty()? {
            return Ok(Self { backup: None });
        }
        let path = lib.root.join("library.db");
        // Connessione propria: le letture dell'interfaccia non aspettano la copia.
        let conn = crate::db::Db::open_reader(&path)?;
        Ok(Self { backup: Some(conn.backup(&path, BACKUP_BEFORE_IMPORT)?) })
    }

    /// Ricontrolla gli originali scritti. Uno che non torna si riscrive dal
    /// file sorgente; se non si può (sorgente sparita o cambiata), il file
    /// rovinato si elimina e l'elemento appena importato viene tolto dal
    /// catalogo: risulta tra i non riusciti e un nuovo import lo riprova.
    /// Se tutto torna il backup si elimina, altrimenti resta. Alla fine il
    /// catalogo è reso durevole sul disco.
    pub fn finish(self, lib: &Library, p: &mut Progress, on_progress: &mut dyn FnMut(&Progress)) {
        if !p.written.is_empty() {
            p.phase = tr!(PhaseVerifying).into();
            on_progress(p);
        }
        let written = std::mem::take(&mut p.written);
        let bad: Vec<&Written> = written.par_iter().filter(|w| !lib.store.verify(&w.hash, w.codec).unwrap_or(false)).collect();
        let mut unverified = Vec::new();
        for w in bad {
            let name = lib.reader().name_for_hash(&w.hash).unwrap_or_else(|_| w.hash[..12].to_string());
            // Nessun purge mentre si riscrive o si elimina il file.
            let _gate = lib.import_guard();
            if heal(lib, w) {
                log::warn!("{name}: originale rovinato alla rilettura, riscritto dalla sorgente");
                continue;
            }
            let _ = std::fs::remove_file(lib.store.path_for(&w.hash));
            let msg = if w.new_asset {
                match lib.db().forget_failed_import(&w.hash) {
                    Ok(()) => {
                        p.imported = p.imported.saturating_sub(1);
                        p.bytes_in = p.bytes_in.saturating_sub(w.orig_size);
                        p.bytes_stored = p.bytes_stored.saturating_sub(w.stored_size);
                        p.failed += 1;
                        tr!(ImportVerifyRemoved, name = name)
                    }
                    Err(e) => {
                        log::warn!("{name}: elemento non tolto dal catalogo: {e:#}");
                        tr!(ImportVerifyFailed, name = name)
                    }
                }
            } else {
                tr!(ImportVerifyFailed, name = name)
            };
            p.error(msg);
            unverified.push(name);
        }
        unverified.sort();
        if unverified.is_empty() {
            if let Some(b) = &self.backup {
                let _ = std::fs::remove_file(b);
            }
        }
        p.unverified = unverified;
        if let Err(e) = lib.db().make_durable(&lib.root.join("library.db")) {
            log::warn!("catalogo non reso durevole a fine import: {e:#}");
        }
    }
}

/// Riscrive dalla sorgente un originale che non ha superato la verifica.
/// Vero se ora è a posto (riletto e registrato).
fn heal(lib: &Library, w: &Written) -> bool {
    let Ok(Some(b)) = lib.store.rewrite_from(&w.source, &w.ext, &w.hash, w.streaming) else { return false };
    lib.store.verify(&w.hash, b.codec).unwrap_or(false)
        && lib.store.durability_barrier(&w.hash).is_ok()
        && lib.db().insert_blob(&w.hash, b.codec, b.orig_size, b.stored_size, true).is_ok()
}

/// Scrive l'elenco completo degli errori in `logs/import-<data>.txt` nella
/// libreria. Restituisce il percorso, o `None` se non ci sono errori.
pub fn write_log(lib: &Library, p: &mut Progress, source: &str) -> Option<String> {
    if p.all_errors.is_empty() {
        return None;
    }
    let dir = lib.root.join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let now = chrono::Local::now();
    let path = dir.join(format!("import-{}.txt", now.format("%Y%m%d-%H%M%S")));
    let mut text = tr!(
        LogHeader,
        version = env!("CARGO_PKG_VERSION"),
        date = now.format(tr!(LogDateFormat)),
        source = source,
        imported = p.imported,
        duplicates = p.duplicates,
        restored = p.restored,
        skipped = p.skipped,
        failed = p.failed,
    );
    for e in &p.all_errors {
        text.push_str(e);
        text.push('\n');
    }
    std::fs::write(&path, text).ok()?;
    // Si tengono gli ultimi 50 registri.
    let mut logs: Vec<_> = std::fs::read_dir(&dir).ok()?.flatten().map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("import-"))).collect();
    logs.sort();
    while logs.len() > 50 {
        let _ = std::fs::remove_file(logs.remove(0));
    }
    let s = path.display().to_string();
    p.log_file = Some(s.clone());
    Some(s)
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
}

fn process(lib: &Library, item: &ImportItem) -> Result<Processed> {
    let path = &item.path;
    let kind = meta::classify(path).ok_or_else(|| anyhow::anyhow!(tr!(UnsupportedFormat)))?;
    let ext = meta::normalized_ext(path).unwrap_or_default();
    let size = std::fs::metadata(path)?.len();

    // Contenuto già in libreria (es. la stessa foto da un'altra sorgente): il
    // codec si legge dal catalogo invece di decodificare il blob.
    let known = |h: &str| lib.reader().blob_codec(h).ok().flatten();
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
    let m = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| meta::read(path, kind))).unwrap_or_default();
    let mtime = std::fs::metadata(path)
        .and_then(|md| md.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        // Il catalogo usa l'ora locale "ingenua" (come l'EXIF): converte.
        .map(|t| t + chrono::Local.offset_from_utc_datetime(&chrono::DateTime::from_timestamp(t, 0).unwrap_or_default().naive_utc()).local_minus_utc() as i64)
        .unwrap_or(0);

    // Miniature subito (normale e piccola insieme), dal file sorgente: evita
    // una decompressione dopo. L'orientamento è già noto: l'EXIF non si rilegge.
    let thumb = lib.thumb_path(&blob.hash);
    let small = lib.small_thumb_path(&blob.hash);
    if !thumbs::usable(&thumb) || !thumbs::usable(&small) {
        let orientation = Some(m.orientation.unwrap_or(1));
        let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| thumbs::render(path, kind, &ext, orientation, thumbs::THUMB_SIZE)))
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

    let filename = item
        .filename
        .clone()
        .or_else(|| path.file_name().map(|f| f.to_string_lossy().into_owned()))
        .unwrap_or_default();

    let screenshot = kind == Kind::Image
        && (item.screenshot
            || crate::db::looks_like_screenshot(&filename, &ext, m.make.as_deref(), m.user_comment.as_deref()));
    let asset = NewAsset {
        hash: blob.hash.clone(),
        kind: kind.as_str().into(),
        filename,
        ext: ext.clone(),
        width: m.width,
        height: m.height,
        orientation: m.orientation,
        taken_at: item.taken_at.or(m.taken_at).or(item.fallback_taken_at).unwrap_or(mtime),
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
    Ok(Processed { blob, asset, ext, streaming })
}

/// Importa una lista di file. `on_progress` è chiamata dopo ogni blocco.
pub fn import_items(
    lib: &Library,
    items: &[ImportItem],
    cancel: &AtomicBool,
    progress: &mut Progress,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<ImportResult> {
    let mut out: ImportResult = vec![None; items.len()];
    // Si somma: il recupero degli orfani arriva con quelli già scartati.
    progress.total += items.len();
    let now = chrono::Utc::now().timestamp();

    let mut written = std::collections::HashSet::new();
    for (chunk_idx, chunk) in items.chunks(CHUNK).enumerate() {
        if cancel.load(Ordering::Relaxed) {
            progress.cancelled = true;
            break;
        }
        // Nessun purge finché il blocco non è scritto nel catalogo: un
        // originale già presente potrebbe sparire tra la scrittura e il commit.
        let _gate = lib.import_guard();
        // Salta ciò che è già stato importato dalla stessa sorgente (import
        // ripetibile) e ciò che l'utente ha eliminato definitivamente.
        let state: Vec<Slot> = {
            let db = lib.db();
            chunk
                .iter()
                .map(|it| -> Result<Slot> {
                    let Some((s, id)) = &it.source else { return Ok(Slot::New) };
                    Ok(match db.source_asset(s, id)? {
                        // Già importato, ma il suo originale non c'è più sul
                        // disco (cancellato, ripristino di un backup): si
                        // riprende dalla sorgente.
                        Some(a) => match db.asset_hash(a)? {
                            Some(h) if lib.store.path_for(&h).exists() => Slot::Known(a),
                            _ => Slot::New,
                        },
                        None if db.is_tombstoned(s, id)? => Slot::Deleted,
                        None => Slot::New,
                    })
                })
                .collect::<Result<_>>()?
        };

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
        if let Some(h) = results.iter().flatten().flatten().find(|p| p.blob.new).map(|p| &p.blob.hash) {
            lib.store.durability_barrier(h)?;
        }

        let db = lib.db();
        // Tutto il blocco in una transazione: se qualcosa fallisce si annulla
        // e la connessione condivisa resta utilizzabile.
        db.atomic(|| -> Result<()> {
            for (i, ((it, st), res)) in chunk.iter().zip(state).zip(results).enumerate() {
                let idx = chunk_idx * CHUNK + i;
                if matches!(st, Slot::New) && res.is_none() {
                    // Annullato prima di iniziare.
                    progress.cancelled = true;
                    continue;
                }
                progress.done += 1;
                progress.current = it.path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                let res = match (st, res) {
                    (Slot::Known(id), _) => {
                        // Reimport da Apple Foto: recupera la marcatura degli
                        // screenshot anche per gli elementi già presenti.
                        if it.screenshot {
                            db.set_screenshot(&[id], true)?;
                        }
                        out[idx] = Some(id);
                        if db.restore_from_trash(id)? {
                            progress.restored += 1;
                        } else {
                            progress.duplicates += 1;
                        }
                        continue;
                    }
                    (Slot::Deleted, _) => {
                        progress.skipped += 1;
                        continue;
                    }
                    (Slot::New, Some(r)) => r,
                    (Slot::New, None) => continue, // escluso sopra
                };
                match res {
                    Ok(p) => {
                        db.insert_blob(&p.blob.hash, p.blob.codec, p.blob.orig_size, p.blob.stored_size, p.blob.new)?;
                        let (id, new) = db.insert_asset(&p.asset, now)?;
                        if p.blob.new && written.insert(p.blob.hash.clone()) {
                            progress.written.push(Written {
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
                            progress.imported += 1;
                            progress.bytes_in += p.blob.orig_size;
                            progress.bytes_stored += p.blob.stored_size;
                        } else if db.restore_from_trash(id)? {
                            // Stesso contenuto di un elemento nel cestino.
                            progress.restored += 1;
                        } else {
                            progress.duplicates += 1;
                        }
                        if let Some((s, sid)) = &it.source {
                            db.map_source(s, sid, id)?;
                        }
                        out[idx] = Some(id);
                    }
                    Err(e) => progress.fail(format!("{}: {e:#}", it.path.display())),
                }
            }
            Ok(())
        })?;
        drop(db);
        on_progress(progress);
    }
    if cancel.load(Ordering::Relaxed) && progress.done < progress.total {
        progress.cancelled = true;
    }
    if progress.imported > 0 {
        lib.db().optimize();
    }
    Ok(out)
}

/// Durata massima del video di una Live Photo abbinata per nome.
const LIVE_MAX_MS: u64 = 6_000;

/// Identità di un file importato da cartella: percorso + dimensione + data di
/// modifica. Il solo percorso non basta: una scheda di memoria formattata e
/// riusata ripropone gli stessi nomi (IMG_0001.JPG) con foto diverse, che
/// altrimenti verrebbero scambiate per "già importate".
fn folder_source_id(p: &Path) -> String {
    let path = p.to_string_lossy();
    match std::fs::metadata(p) {
        Ok(md) => {
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            format!("{path}|{}|{mtime}", md.len())
        }
        Err(_) => path.into_owned(),
    }
}

/// Elenca i file supportati in una cartella (ricorsivamente), ordinati.
/// Se `cancel` diventa vero si ferma subito e restituisce `None`.
pub fn scan_folder(root: &Path, cancel: &AtomicBool) -> Option<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            // La cartella scelta dall'utente si importa sempre, anche se nascosta.
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            // Salta file nascosti e pacchetti di librerie (vanno importati col loro importer).
            !name.starts_with('.') && !name.ends_with(".photoslibrary") && !name.ends_with(".photoapp")
        })
        // Controllo a ogni voce: su dischi lenti o di rete la scansione dura minuti.
        .take_while(|_| !cancel.load(Ordering::Relaxed))
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && meta::classify(e.path()).is_some())
        .map(|e| e.into_path())
        .collect();
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    files.sort();
    Some(files)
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
    import_folder_as(lib, root, &root.display().to_string(), Progress::default(), cancel, on_progress)
}

/// Come [`import_folder`], con il nome della sorgente da scrivere nel
/// registro e un avanzamento di partenza (es. gli orfani non riconosciuti).
pub(crate) fn import_folder_as(
    lib: &Library,
    root: &Path,
    source: &str,
    seed: Progress,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<Progress> {
    let mut progress = Progress { phase: tr!(PhaseScanning).into(), ..seed };
    on_progress(&progress);
    let Some(files) = scan_folder(root, cancel) else {
        progress.cancelled = true;
        progress.phase = tr!(PhaseDone).into();
        on_progress(&progress);
        return Ok(progress);
    };
    let items: Vec<ImportItem> = files
        .iter()
        .map(|p| ImportItem {
            path: p.clone(),
            source: Some(("folder".into(), folder_source_id(p))),
            ..Default::default()
        })
        .collect();
    let guard = ImportGuard::begin(lib)?;
    progress.phase = tr!(PhaseImporting).into();
    let ids = import_items(lib, &items, cancel, &mut progress, on_progress)?;

    // Abbinamento Live Photo.
    let mut stems: HashMap<(PathBuf, String), (Option<i64>, Option<i64>)> = HashMap::new();
    for (p, id) in files.iter().zip(&ids) {
        let Some(id) = id else { continue };
        let key = (
            p.parent().map(Path::to_path_buf).unwrap_or_default(),
            p.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default(),
        );
        let e = stems.entry(key).or_default();
        match meta::classify(p) {
            Some(Kind::Video) => e.1 = Some(*id),
            Some(Kind::Image) => e.0 = Some(*id),
            _ => {}
        }
    }
    let db = lib.db();
    for (photo, video) in stems.values() {
        if let (Some(p), Some(v)) = (photo, video) {
            // Stesso nome non basta: un video lungo accanto a una foto omonima
            // resta un video a sé. Le Live Photo durano pochi secondi.
            if db.duration_ms(*v)?.is_some_and(|d| d <= LIVE_MAX_MS) {
                db.link_live(*p, *v)?;
            }
        }
    }
    drop(db);
    guard.finish(lib, &mut progress, on_progress);
    write_log(lib, &mut progress, source);
    progress.phase = tr!(PhaseDone).into();
    on_progress(&progress);
    Ok(progress)
}
