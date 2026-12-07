//! Pipeline di import: hash + compressione verificata + metadati + miniatura
//! in parallelo, scrittura nel catalogo a blocchi in transazione.

use crate::db::NewAsset;
use crate::library::Library;
use crate::meta::{self, Kind};
use crate::thumbs;
use chrono::TimeZone;
use anyhow::Result;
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
    pub bytes_in: u64,
    pub bytes_stored: u64,
    pub current: String,
    pub errors: Vec<String>,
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
}

fn process(lib: &Library, item: &ImportItem) -> Result<Processed> {
    let path = &item.path;
    let kind = meta::classify(path).ok_or_else(|| anyhow::anyhow!("formato non supportato"))?;
    let ext = meta::normalized_ext(path).unwrap_or_default();
    let size = std::fs::metadata(path)?.len();

    let blob = if kind == Kind::Video || size > STREAM_THRESHOLD {
        lib.store.put_file_streaming(path)?
    } else {
        // Il file intero più i buffer di compressione: con molti file grandi
        // (TIFF, PSD) in parallelo la memoria va contingentata.
        let _budget = MemoryBudget::acquire(size.saturating_mul(3));
        let data = std::fs::read(path)?;
        lib.store.put_bytes(&data, &ext)?
    };

    let m = meta::read(path, kind);
    let mtime = std::fs::metadata(path)
        .and_then(|md| md.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        // Il catalogo usa l'ora locale "ingenua" (come l'EXIF): converte.
        .map(|t| t + chrono::Local.offset_from_utc_datetime(&chrono::DateTime::from_timestamp(t, 0).unwrap_or_default().naive_utc()).local_minus_utc() as i64)
        .unwrap_or(0);

    // Miniatura subito, dal file sorgente (evita una decompressione dopo).
    let thumb = lib.thumb_path(&blob.hash);
    if !thumb.exists() {
        match thumbs::render(path, kind, &ext, m.orientation, thumbs::THUMB_SIZE) {
            Ok(img) => {
                let _ = thumbs::save_jpeg(&img, &thumb, 80);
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

    let asset = NewAsset {
        hash: blob.hash.clone(),
        kind: kind.as_str().into(),
        filename,
        ext,
        width: m.width,
        height: m.height,
        orientation: m.orientation,
        taken_at: item.taken_at.or(m.taken_at).or(item.fallback_taken_at).unwrap_or(mtime),
        tz_offset: item.tz_offset.or(m.tz_offset),
        lat: item.lat.or(m.lat),
        lon: item.lon.or(m.lon),
        make: m.make,
        model: m.model,
        lens: m.lens,
        duration_ms: m.duration_ms,
        favorite: item.favorite,
        hidden: item.hidden,
        title: item.title.clone(),
        caption: item.caption.clone(),
    };
    Ok(Processed { blob, asset })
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
    progress.total = items.len();
    let now = chrono::Utc::now().timestamp();

    for (chunk_idx, chunk) in items.chunks(CHUNK).enumerate() {
        if cancel.load(Ordering::Relaxed) {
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
                        Some(a) => Slot::Known(a),
                        None if db.is_tombstoned(s, id)? => Slot::Deleted,
                        None => Slot::New,
                    })
                })
                .collect::<Result<_>>()?
        };

        let results: Vec<Option<Result<Processed>>> = chunk
            .par_iter()
            .zip(state.par_iter())
            .map(|(it, st)| matches!(st, Slot::New).then(|| process(lib, it)))
            .collect();

        let db = lib.db();
        // Tutto il blocco in una transazione: se qualcosa fallisce si annulla
        // e la connessione condivisa resta utilizzabile.
        db.atomic(|| -> Result<()> {
            for (i, ((it, st), res)) in chunk.iter().zip(state).zip(results).enumerate() {
                let idx = chunk_idx * CHUNK + i;
                progress.done += 1;
                progress.current = it.path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                let res = match (st, res) {
                    (Slot::Known(id), _) => {
                        out[idx] = Some(id);
                        progress.duplicates += 1;
                        continue;
                    }
                    (Slot::Deleted, _) => {
                        progress.skipped += 1;
                        continue;
                    }
                    (Slot::New, Some(r)) => r,
                    (Slot::New, None) => continue, // non accade: ogni nuovo elemento è elaborato
                };
                match res {
                    Ok(p) => {
                        db.insert_blob(&p.blob.hash, p.blob.codec.as_str(), p.blob.orig_size, p.blob.stored_size)?;
                        let (id, new) = db.insert_asset(&p.asset, now)?;
                        if new {
                            progress.imported += 1;
                            progress.bytes_in += p.blob.orig_size;
                            progress.bytes_stored += p.blob.stored_size;
                        } else {
                            progress.duplicates += 1;
                        }
                        if let Some((s, sid)) = &it.source {
                            db.map_source(s, sid, id)?;
                        }
                        out[idx] = Some(id);
                    }
                    Err(e) => {
                        progress.failed += 1;
                        if progress.errors.len() < 200 {
                            progress.errors.push(format!("{}: {e:#}", it.path.display()));
                        }
                    }
                }
            }
            Ok(())
        })?;
        drop(db);
        on_progress(progress);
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
pub fn scan_folder(root: &Path) -> Vec<PathBuf> {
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
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && meta::classify(e.path()).is_some())
        .map(|e| e.into_path())
        .collect();
    files.sort();
    files
}

/// Importa una cartella e collega le Live Photo (stessa base del nome: IMG_1.HEIC + IMG_1.MOV).
pub fn import_folder(
    lib: &Library,
    root: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<Progress> {
    let mut progress = Progress { phase: "Scansione".into(), ..Default::default() };
    on_progress(&progress);
    let files = scan_folder(root);
    let items: Vec<ImportItem> = files
        .iter()
        .map(|p| ImportItem {
            path: p.clone(),
            source: Some(("folder".into(), folder_source_id(p))),
            ..Default::default()
        })
        .collect();
    progress.phase = "Importazione".into();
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
    progress.phase = "Completato".into();
    on_progress(&progress);
    Ok(progress)
}
