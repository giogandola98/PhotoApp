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

    /// Da tenere per tutta la scrittura di un blocco di import.
    pub(crate) fn import_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.store_gate.read().unwrap_or_else(|e| e.into_inner())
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
    fn full_image(&self, a: &AssetDetail) -> Result<image::DynamicImage> {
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

    /// Esporta le foto con le modifiche applicate (JPEG alta qualità).
    /// Le foto senza modifiche vengono esportate come originali identici.
    pub fn export_edited(&self, ids: &[i64], dest: &Path) -> Result<usize> {
        std::fs::create_dir_all(dest)?;
        let mut n = 0;
        for &id in ids {
            let a = self.asset(id)?;
            let adj = a.adjustments.as_deref().and_then(Adjustments::parse);
            let stem = Path::new(&a.filename).file_stem().and_then(|s| s.to_str()).unwrap_or("foto").to_string();
            match adj {
                Some(adj) if a.kind != "video" => {
                    let img = self.full_image(&a)?;
                    let out = image::DynamicImage::ImageRgb8(edits::apply(&img, &adj));
                    let mut target = dest.join(format!("{stem}.jpg"));
                    let mut i = 1;
                    while target.exists() {
                        target = dest.join(format!("{stem} ({i}).jpg"));
                        i += 1;
                    }
                    thumbs::save_jpeg(&out, &target, 95)?;
                }
                _ => {
                    self.export(&[id], dest)?;
                }
            }
            n += 1;
        }
        Ok(n)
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

    fn export_blob(&self, a: &AssetDetail, target: &Path) -> Result<()> {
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
}
