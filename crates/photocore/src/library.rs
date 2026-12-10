//! Una libreria è una cartella autosufficiente (spostabile su un disco esterno):
//!
//! ```text
//! Foto.photoapp/
//!   library.db          catalogo SQLite
//!   originals/ab/<hash> originali (eventualmente compressi lossless)
//!   cache/thumbs/…      miniature, rigenerabili
//!   cache/previews/…    anteprime grandi, rigenerabili
//! ```

use crate::db::{AssetDetail, Db};
use crate::edits::{self, Adjustments};
use crate::meta::Kind;
use crate::store::{BlobStore, Codec};
use crate::thumbs;
use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use crate::faces::{self, FaceModels};
use image::RgbImage;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard};

pub struct Library {
    pub root: PathBuf,
    /// Unica connessione di scrittura.
    db: Mutex<Db>,
    /// Connessioni di sola lettura per le richieste dell'interfaccia.
    readers: Vec<Mutex<Db>>,
    pub store: BlobStore,
    /// Import (condiviso) ed eliminazione definitiva (esclusiva) non si
    /// sovrappongono: un import che trova un originale già presente non deve
    /// vederselo cancellare da un purge prima di aver scritto il catalogo.
    store_gate: RwLock<()>,
}

/// File su disco con i byte originali; se temporaneo viene cancellato al drop.
pub struct Materialized {
    pub path: PathBuf,
    _tmp: Option<tempfile::TempPath>,
}

pub fn kind_of(s: &str) -> Kind {
    match s {
        "raw" => Kind::Raw,
        "video" => Kind::Video,
        _ => Kind::Image,
    }
}

impl Library {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(root.join("cache"))?;
        let path = root.join("library.db");
        let db = Db::open(&path).context("apertura catalogo")?;
        let readers = (0..3).map(|_| Db::open_reader(&path).map(Mutex::new)).collect::<Result<_>>()?;
        let store = BlobStore::new(root.join("originals"))?;
        Ok(Self { root, db: Mutex::new(db), readers, store, store_gate: RwLock::new(()) })
    }

    /// Backup automatico del catalogo, al massimo uno al giorno (ne tiene
    /// gli ultimi `BACKUPS_KEPT`). Usa una connessione propria di sola
    /// lettura: l'app resta utilizzabile mentre copia.
    pub fn backup_if_due(&self) -> Result<Option<PathBuf>> {
        let path = self.root.join("library.db");
        let dir = crate::db::backup_dir(&path);
        let newest = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with("-giornaliero.db"))
            .filter_map(|e| e.metadata().and_then(|m| m.modified()).ok())
            .max();
        if newest.and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() < 24 * 3600) {
            return Ok(None);
        }
        if self.reader().stats()?.assets == 0 {
            return Ok(None);
        }
        let conn = Db::open_reader(&path)?;
        Ok(Some(conn.backup(&path, "giornaliero")?))
    }

    /// Backup disponibili, dal più recente: (nome del file, byte).
    pub fn backups(&self) -> Vec<(String, u64)> {
        let dir = crate::db::backup_dir(&self.root.join("library.db"));
        let mut v: Vec<(String, u64)> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                (n.starts_with("library-") && n.ends_with(".db")).then(|| (n, e.metadata().map(|m| m.len()).unwrap_or(0)))
            })
            .collect();
        v.sort_by(|a, b| b.0.cmp(&a.0));
        v
    }

    /// Dati di scatto: per gli elementi importati prima della v2 del catalogo
    /// vengono letti dal file la prima volta che servono, poi ricordati.
    pub fn shot_info(&self, a: &AssetDetail) -> Result<crate::db::ShotInfo> {
        if a.exif_read || a.kind == "video" {
            return Ok(a.shot.clone());
        }
        let m = self.materialize(&a.hash, &a.ext)?;
        let meta = crate::meta::read(&m.path, kind_of(&a.kind));
        let s = crate::db::ShotInfo { iso: meta.iso, exposure: meta.exposure, fnumber: meta.fnumber, focal: meta.focal };
        self.db().set_shot_info(a.id, &s)?;
        Ok(s)
    }

    /// Da tenere per tutta la scrittura di un blocco di import.
    pub(crate) fn import_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.store_gate.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Rimette un backup al posto del catalogo. Va chiamato a libreria
    /// chiusa; il catalogo attuale viene conservato tra i backup.
    pub fn restore_backup(root: &Path, name: &str) -> Result<()> {
        let path = root.join("library.db");
        let dir = crate::db::backup_dir(&path);
        // Solo un nome di file della cartella dei backup, niente percorsi.
        if name.contains(['/', '\\']) || !name.ends_with(".db") {
            anyhow::bail!("backup non valido");
        }
        let src = dir.join(name);
        anyhow::ensure!(src.is_file(), "backup «{name}» non trovato");
        // Il backup deve essere un catalogo leggibile prima di toccare nulla.
        Db::open_reader(&src)?.stats().context("il backup non è un catalogo valido")?;
        // Il catalogo attuale finisce tra i backup. Se è troppo danneggiato
        // per aprirlo, se ne conserva comunque una copia grezza.
        let saved = Db::open(&path).and_then(|db| {
            db.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            db.backup(&path, "prima-del-ripristino")
        });
        if saved.is_err() && path.exists() {
            std::fs::create_dir_all(&dir)?;
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
            std::fs::copy(&path, dir.join(format!("library-{stamp}-danneggiato.db")))?;
        }
        let tmp = root.join("library.db.restore");
        std::fs::copy(&src, &tmp)?;
        std::fs::File::open(&tmp)?.sync_all()?;
        for ext in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(root.join(format!("library.db{ext}")));
        }
        std::fs::rename(&tmp, &path)?;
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

    pub fn thumb_path(&self, hash: &str) -> PathBuf {
        self.root.join("cache/thumbs").join(&hash[..2]).join(format!("{hash}.jpg"))
    }

    pub fn preview_path(&self, hash: &str) -> PathBuf {
        self.root.join("cache/previews").join(&hash[..2]).join(format!("{hash}.jpg"))
    }

    pub fn asset(&self, id: i64) -> Result<AssetDetail> {
        self.reader().asset(id)?.ok_or_else(|| anyhow!("asset {id} inesistente"))
    }

    /// Rende disponibile l'originale come file (senza copia se non è compresso).
    pub fn materialize(&self, hash: &str, ext: &str) -> Result<Materialized> {
        let codec = Codec::parse(&self.reader().blob_codec(hash)?.unwrap_or_else(|| "raw".into()))?;
        if codec == Codec::Raw {
            return Ok(Materialized { path: self.store.path_for(hash), _tmp: None });
        }
        let data = self.store.read(hash, codec)?;
        let mut tmp = tempfile::Builder::new().suffix(&format!(".{ext}")).tempfile()?;
        std::io::Write::write_all(&mut tmp, &data)?;
        let tmp = tmp.into_temp_path();
        Ok(Materialized { path: tmp.to_path_buf(), _tmp: Some(tmp) })
    }


    /// Contenuto da mostrare: la versione modificata se presente, con il suo
    /// tipo e l'orientamento da applicare (le modifiche sono già raddrizzate).
    fn display(a: &AssetDetail) -> (String, String, Kind, Option<u16>) {
        match (&a.edited_hash, &a.edited_ext) {
            (Some(h), Some(e)) => (h.clone(), e.clone(), Kind::Image, None),
            _ => (a.hash.clone(), a.ext.clone(), kind_of(&a.kind), a.orientation),
        }
    }

    /// Miniatura piccola (lato lungo `thumbs::SMALL_THUMB`), ricavata da quella
    /// normale: per le celle piccole della griglia, 4 volte meno pixel.
    pub fn thumbnail_small(&self, id: i64) -> Result<PathBuf> {
        let big = self.thumbnail(id)?;
        let name = big.file_name().ok_or_else(|| anyhow!("miniatura senza nome"))?;
        let hash_dir = big.parent().and_then(|p| p.file_name()).ok_or_else(|| anyhow!("miniatura senza cartella"))?;
        let dest = self.root.join("cache/thumbs-s").join(hash_dir).join(name);
        if !dest.exists() {
            let img = image::open(&big)?;
            let small = img.thumbnail(thumbs::SMALL_THUMB, thumbs::SMALL_THUMB);
            thumbs::save_jpeg(&small, &dest, 78)?;
        }
        Ok(dest)
    }

    /// Percorso della miniatura, generandola se manca. Se la foto ha
    /// regolazioni, la miniatura le riflette.
    pub fn thumbnail(&self, id: i64) -> Result<PathBuf> {
        let a = self.asset(id)?;
        let (hash, ext, kind, orientation) = Self::display(&a);
        let base = self.thumb_path(&hash);
        if !base.exists() {
            // Un file che non si riesce a decodificare (video rotto, formato
            // senza ffmpeg) non va ritentato a ogni scorrimento: ogni tentativo
            // può tenere occupato un thread fino al timeout dello strumento.
            if thumbs::recently_failed(&base) {
                anyhow::bail!("miniatura non disponibile");
            }
            let img = self
                .materialize(&hash, &ext)
                .and_then(|m| thumbs::render(&m.path, kind, &ext, orientation, thumbs::THUMB_SIZE))
                .inspect_err(|_| thumbs::mark_failed(&base))?;
            thumbs::save_jpeg(&img, &base, 80)?;
        }
        let Some((json, adj)) = a.adjustments.as_deref().and_then(|j| Adjustments::parse(j).map(|x| (j, x))) else {
            return Ok(base);
        };
        let dest = base.with_file_name(format!("{hash}-{}.jpg", edits::version(json)));
        if !dest.exists() {
            let img = image::open(&base)?;
            let out = image::DynamicImage::ImageRgb8(edits::apply(&img, &adj));
            thumbs::save_jpeg(&out, &dest, 80)?;
            // Elimina le miniature di versioni precedenti delle regolazioni.
            let prefix = format!("{hash}-");
            if let Ok(rd) = std::fs::read_dir(base.parent().unwrap()) {
                for e in rd.flatten() {
                    let n = e.file_name();
                    let n = n.to_string_lossy();
                    if n.starts_with(&prefix) && e.path() != dest {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
        Ok(dest)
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
        if dest.exists() {
            return Ok(Some(dest));
        }
        let m = self.materialize(&hash, &ext)?;
        let img = thumbs::render(&m.path, kind, &ext, orientation, thumbs::PREVIEW_SIZE)?;
        thumbs::save_jpeg(&img, &dest, 90)?;
        Ok(Some(dest))
    }

    /// Byte da mostrare nel visualizzatore quando il formato è nativo.
    pub fn display_bytes(&self, id: i64) -> Result<(Vec<u8>, String)> {
        let a = self.asset(id)?;
        let (hash, ext, _, _) = Self::display(&a);
        let codec = Codec::parse(&self.reader().blob_codec(&hash)?.unwrap_or_else(|| "raw".into()))?;
        Ok((self.store.read(&hash, codec)?, ext))
    }

    /// Esporta gli originali, identici bit per bit a quelli importati: i byte
    /// scritti vengono confrontati con l'hash del catalogo. Non sovrascrive mai
    /// file già presenti nella cartella di destinazione.
    pub fn export(&self, ids: &[i64], dest: &Path) -> Result<usize> {
        std::fs::create_dir_all(dest)?;
        let mut n = 0;
        for &id in ids {
            let a = self.asset(id)?;
            // Solo il nome del file: niente percorsi assoluti o "..".
            let name = Path::new(&a.filename).file_name().and_then(|s| s.to_str()).filter(|s| !s.is_empty()).unwrap_or("foto");
            let stem = Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("foto").to_string();
            let ext = Path::new(name).extension().and_then(|s| s.to_str()).unwrap_or(&a.ext).to_string();
            let video = match a.live_video_id {
                Some(v) => Some(self.asset(v)?),
                None => None,
            };
            // Nome libero sia per la foto sia per l'eventuale video Live.
            let mut i = 0;
            let base = loop {
                let b = if i == 0 { stem.clone() } else { format!("{stem} ({i})") };
                let free = !dest.join(format!("{b}.{ext}")).exists()
                    && video.as_ref().is_none_or(|v| !dest.join(format!("{b}.{}", v.ext)).exists());
                if free {
                    break b;
                }
                i += 1;
            };
            self.export_blob(&a, &dest.join(format!("{base}.{ext}")))?;
            if let Some(v) = &video {
                self.export_blob(v, &dest.join(format!("{base}.{}", v.ext)))?;
            }
            n += 1;
        }
        Ok(n)
    }

    pub(crate) fn export_blob(&self, a: &AssetDetail, target: &Path) -> Result<()> {
        let mut f = std::io::BufWriter::new(std::fs::OpenOptions::new().write(true).create_new(true).open(target)?);
        let res = self
            .store
            .copy_to(&a.hash, Codec::parse(&a.codec)?, &mut f)
            .and_then(|h| Ok(std::io::Write::flush(&mut f).map(|_| h)?));
        match res {
            Ok(h) if h == a.hash => Ok(()),
            other => {
                drop(f);
                let _ = std::fs::remove_file(target);
                match other {
                    Err(e) => Err(e),
                    _ => Err(anyhow!("{}: il contenuto esportato non corrisponde all'originale", a.filename)),
                }
            }
        }
    }

    /// Elimina definitivamente: catalogo, originali non più usati, miniature e
    /// anteprime. Restituisce (elementi eliminati, byte liberati sul disco).
    pub fn purge(&self, ids: &[i64]) -> Result<(usize, u64)> {
        if ids.is_empty() {
            return Ok((0, 0));
        }
        let _gate = self.store_gate.write().unwrap_or_else(|e| e.into_inner());
        let (purged, freed) = self.db().purge(ids)?;
        // Copie di lavoro per gli editor esterni (per id).
        for id in &purged {
            let _ = std::fs::remove_dir_all(self.root.join("cache/edit").join(id.to_string()));
        }
        let mut bytes = 0;
        for (hash, size) in &freed {
            // Prima il catalogo, poi i file: un'interruzione lascia al massimo
            // file orfani, mai voci del catalogo senza originale.
            if std::fs::remove_file(self.store.path_for(hash)).is_ok() {
                bytes += size;
            }
            let _ = std::fs::remove_file(self.preview_path(hash));
            let thumb = self.thumb_path(hash);
            let prefix = format!("{hash}-");
            // Miniature piccole (stessi nomi di quelle normali, in un'altra cartella).
            let small_dir = self.root.join("cache/thumbs-s").join(&hash[..2]);
            for e in std::fs::read_dir(&small_dir).into_iter().flatten().flatten() {
                let n = e.file_name();
                let n = n.to_string_lossy();
                if n.starts_with(&prefix) || n == format!("{hash}.jpg") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
            if let Some(dir) = thumb.parent() {
                let _ = std::fs::remove_file(&thumb);
                for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                    if e.file_name().to_string_lossy().starts_with(&prefix) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
        Ok((purged.len(), bytes))
    }

    /// Svuota il cestino: tutto, oppure solo gli elementi eliminati da più di
    /// `older_than_secs` secondi (pulizia automatica).
    pub fn empty_trash(&self, older_than_secs: Option<i64>) -> Result<(usize, u64)> {
        let before = older_than_secs.map(|s| chrono::Utc::now().timestamp() - s);
        let ids = self.reader().trashed_ids(before)?;
        self.purge(&ids)
    }

    /// Originali su disco che il catalogo non conosce più (es. dopo il
    /// ripristino di un backup o un import interrotto). Esclude quelli
    /// scritti negli ultimi minuti, che potrebbero appartenere a un import
    /// ancora in corso.
    pub fn orphans(&self) -> Result<Vec<(String, u64)>> {
        let known: std::collections::HashSet<String> = self.reader().blobs()?.into_iter().map(|(h, _)| h).collect();
        Ok(self
            .store
            .list()
            .into_iter()
            .filter(|(h, _)| !known.contains(h))
            .filter_map(|(h, p)| {
                let md = std::fs::metadata(&p).ok()?;
                let recent = md.modified().ok()?.elapsed().map(|a| a.as_secs() < 600).unwrap_or(true);
                (!recent).then_some((h, md.len()))
            })
            .collect())
    }

    /// Riporta gli originali orfani nella libreria come nuovi elementi
    /// (date e posizione si rileggono dai file). Restituisce l'esito dell'import.
    pub fn recover_orphans(
        &self,
        cancel: &std::sync::atomic::AtomicBool,
        on_progress: &mut dyn FnMut(&crate::import::Progress),
    ) -> Result<crate::import::Progress> {
        let dir = tempfile::tempdir_in(self.root.join("cache"))?;
        for (hash, _) in self.orphans()? {
            let src = self.store.path_for(&hash);
            let codec = crate::store::detect_codec(&src)?;
            let mut bytes = Vec::new();
            self.store.copy_to(&hash, codec, &mut bytes)?;
            let ext = sniff_ext(&bytes).unwrap_or("bin");
            std::fs::write(dir.path().join(format!("recuperato-{}.{ext}", &hash[..12])), bytes)?;
        }
        crate::import::import_folder(self, dir.path(), cancel, on_progress)
    }

    /// Elimina gli originali orfani e i file temporanei rimasti.
    /// Restituisce (file eliminati, byte liberati).
    pub fn delete_orphans(&self) -> Result<(usize, u64)> {
        let _gate = self.store_gate.write().unwrap_or_else(|e| e.into_inner());
        let mut n = 0;
        let mut bytes = 0;
        for (hash, size) in self.orphans()? {
            // Ricontrollo sotto il lucchetto: nel frattempo potrebbe essere stato reimportato.
            if self.reader().blob_codec(&hash)?.is_some() {
                continue;
            }
            if std::fs::remove_file(self.store.path_for(&hash)).is_ok() {
                n += 1;
                bytes += size;
            }
        }
        for p in self.store.stale_temps() {
            let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            if std::fs::remove_file(&p).is_ok() {
                n += 1;
                bytes += size;
            }
        }
        Ok((n, bytes))
    }

    /// Controllo a campione di `n` originali scelti a caso: per accorgersi
    /// presto di un disco che si sta guastando senza rileggere tutto.
    pub fn verify_sample(&self, n: usize) -> Result<Vec<String>> {
        let mut blobs = self.reader().blobs()?;
        let seed = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64;
        // Mescolamento leggero (xorshift), basta per scegliere un campione.
        let mut x = seed | 1;
        for i in (1..blobs.len()).rev() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            blobs.swap(i, (x % (i as u64 + 1)) as usize);
        }
        blobs.truncate(n);
        Ok(blobs
            .into_iter()
            .filter(|(h, c)| !Codec::parse(c).and_then(|c| self.store.verify(h, c)).unwrap_or(false))
            .map(|(h, _)| h)
            .collect())
    }

    /// Verifica l'integrità di tutti gli originali. Restituisce gli hash corrotti.
    pub fn verify_all(&self) -> Result<Vec<String>> {
        let blobs = self.reader().blobs()?;
        use rayon::prelude::*;
        Ok(blobs
            .par_iter()
            .filter(|(h, c)| {
                !Codec::parse(c).and_then(|c| self.store.verify(h, c)).unwrap_or(false)
            })
            .map(|(h, _)| h.clone())
            .collect())
    }

    // ---- Volti ----

    fn face_crop_path(&self, face: i64) -> PathBuf {
        self.root.join("cache/faces").join(format!("{:02x}", face & 0xff)).join(format!("{face}.jpg"))
    }

    /// Analizza le foto non ancora esaminate, a blocchi, finché non finiscono
    /// o `cancel` diventa vero; poi raggruppa i volti in persone.
    /// `on_progress(analizzate, totale)`.
    pub fn scan_faces(
        &self,
        models: &FaceModels,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(i64, i64),
    ) -> Result<()> {
        use rayon::prelude::*;
        let version = faces::ANALYSIS_VERSION;
        // Metà dei core: l'app deve restare reattiva.
        let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(1));
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|i| format!("faces-{i}")).build()?;
        let mut since_cluster = 0usize;
        loop {
            let (done, total) = self.reader().faces_progress(version)?;
            on_progress(done, total);
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let ids = self.reader().faces_pending(version, threads * 4)?;
            if ids.is_empty() {
                break;
            }
            let results: Vec<(i64, Result<FacesFound>)> = pool.install(|| {
                ids.par_iter()
                    .map(|&id| {
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.analyze_faces(id, models)))
                            .unwrap_or_else(|_| Err(anyhow!("errore interno nell'analisi")));
                        (id, r)
                    })
                    .collect()
            });
            for (id, r) in results {
                match r {
                    Ok((found, crops)) => {
                        since_cluster += found.len();
                        let face_ids = self.db().save_faces(id, version, &found)?;
                        for (fid, crop) in face_ids.iter().zip(crops) {
                            let _ = thumbs::save_jpeg(&image::DynamicImage::ImageRgb8(crop), &self.face_crop_path(*fid), 85);
                        }
                    }
                    Err(err) => {
                        log::warn!("volti: elemento {id} non analizzabile: {err:#}");
                        self.db().mark_faces_done(id, version)?;
                    }
                }
            }
            // Ogni tanto si raggruppa, così le persone compaiono mentre l'analisi procede.
            if since_cluster >= 500 {
                self.cluster_faces()?;
                since_cluster = 0;
            }
        }
        self.cluster_faces()
    }

    /// Volti di una foto, con il ritaglio di ciascuno.
    fn analyze_faces(&self, id: i64, models: &FaceModels) -> Result<FacesFound> {
        let a = self.asset(id)?;
        let (hash, ext, kind, orientation) = Self::display(&a);
        let m = self.materialize(&hash, &ext)?;
        let img = thumbs::render(&m.path, kind, &ext, orientation, faces::ANALYSIS_SIZE)?.to_rgb8();
        let found = models.analyze(&img)?;
        let crops = found.iter().map(|f| faces::crop_face(&img, f.rect.map(f64::from), FACE_CROP)).collect();
        Ok((found, crops))
    }

    /// Raggruppa in persone i volti che non ne hanno ancora una.
    pub fn cluster_faces(&self) -> Result<()> {
        let vecs = self.reader().face_vectors()?;
        let c = faces::cluster(&vecs, faces::SAME_PERSON, faces::MIN_GROUP);
        if c.assign.is_empty() && c.new_groups.is_empty() {
            return Ok(());
        }
        let now = chrono::Utc::now().timestamp();
        self.db().apply_clusters(&c.assign, &c.new_groups, now)
    }

    /// Immagine quadrata di un volto (generata dalla miniatura se manca).
    pub fn face_image(&self, face: i64) -> Result<PathBuf> {
        let dest = self.face_crop_path(face);
        if dest.exists() {
            return Ok(dest);
        }
        let (asset, rect) = self.reader().face_rect(face)?.ok_or_else(|| anyhow!("volto {face} inesistente"))?;
        let a = self.asset(asset)?;
        let (hash, ..) = Self::display(&a);
        let mut thumb = self.thumb_path(&hash);
        if !thumb.exists() {
            thumb = self.thumbnail(asset)?;
        }
        let img = image::open(&thumb)?.to_rgb8();
        let crop = faces::crop_face(&img, rect, FACE_CROP);
        thumbs::save_jpeg(&image::DynamicImage::ImageRgb8(crop), &dest, 85)?;
        Ok(dest)
    }
}

/// Volti trovati in una foto, con il ritaglio di ciascuno.
type FacesFound = (Vec<faces::Face>, Vec<RgbImage>);

/// Lato dei ritagli dei volti (pixel).
const FACE_CROP: u32 = 192;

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
    if at(0, b"BM") {
        return Some("bmp");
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
    None
}
