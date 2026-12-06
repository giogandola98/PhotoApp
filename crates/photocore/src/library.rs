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
use crate::meta::Kind;
use crate::store::{BlobStore, Codec};
use crate::thumbs;
use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

pub struct Library {
    pub root: PathBuf,
    db: Mutex<Db>,
    pub store: BlobStore,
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
        let db = Db::open(&root.join("library.db")).context("apertura catalogo")?;
        let store = BlobStore::new(root.join("originals"))?;
        Ok(Self { root, db: Mutex::new(db), store })
    }

    pub fn db(&self) -> MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn thumb_path(&self, hash: &str) -> PathBuf {
        self.root.join("cache/thumbs").join(&hash[..2]).join(format!("{hash}.jpg"))
    }

    pub fn preview_path(&self, hash: &str) -> PathBuf {
        self.root.join("cache/previews").join(&hash[..2]).join(format!("{hash}.jpg"))
    }

    pub fn asset(&self, id: i64) -> Result<AssetDetail> {
        self.db().asset(id)?.ok_or_else(|| anyhow!("asset {id} inesistente"))
    }

    /// Rende disponibile l'originale come file (senza copia se non è compresso).
    pub fn materialize(&self, hash: &str, ext: &str) -> Result<Materialized> {
        let codec = Codec::parse(&self.db().blob_codec(hash)?.unwrap_or_else(|| "raw".into()))?;
        if codec == Codec::Raw {
            return Ok(Materialized { path: self.store.path_for(hash), _tmp: None });
        }
        let data = self.store.read(hash, codec)?;
        let mut tmp = tempfile::Builder::new().suffix(&format!(".{ext}")).tempfile()?;
        std::io::Write::write_all(&mut tmp, &data)?;
        let tmp = tmp.into_temp_path();
        Ok(Materialized { path: tmp.to_path_buf(), _tmp: Some(tmp) })
    }

    pub fn original_bytes(&self, id: i64) -> Result<(Vec<u8>, String)> {
        let a = self.asset(id)?;
        let codec = Codec::parse(&a.codec)?;
        Ok((self.store.read(&a.hash, codec)?, a.ext))
    }

    /// Contenuto da mostrare: la versione modificata se presente, con il suo
    /// tipo e l'orientamento da applicare (le modifiche sono già raddrizzate).
    fn display(a: &AssetDetail) -> (String, String, Kind, Option<u16>) {
        match (&a.edited_hash, &a.edited_ext) {
            (Some(h), Some(e)) => (h.clone(), e.clone(), Kind::Image, None),
            _ => (a.hash.clone(), a.ext.clone(), kind_of(&a.kind), a.orientation),
        }
    }

    /// Percorso della miniatura, generandola se manca.
    pub fn thumbnail(&self, id: i64) -> Result<PathBuf> {
        let a = self.asset(id)?;
        let (hash, ext, kind, orientation) = Self::display(&a);
        let dest = self.thumb_path(&hash);
        if dest.exists() {
            return Ok(dest);
        }
        let m = self.materialize(&hash, &ext)?;
        let img = thumbs::render(&m.path, kind, &ext, orientation, thumbs::THUMB_SIZE)?;
        thumbs::save_jpeg(&img, &dest, 80)?;
        Ok(dest)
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
        let codec = Codec::parse(&self.db().blob_codec(&hash)?.unwrap_or_else(|| "raw".into()))?;
        Ok((self.store.read(&hash, codec)?, ext))
    }

    /// Esporta gli originali, identici bit per bit a quelli importati.
    pub fn export(&self, ids: &[i64], dest: &Path) -> Result<usize> {
        std::fs::create_dir_all(dest)?;
        let mut n = 0;
        for &id in ids {
            let a = self.asset(id)?;
            let data = self.store.read(&a.hash, Codec::parse(&a.codec)?)?;
            let mut target = dest.join(&a.filename);
            let mut i = 1;
            while target.exists() {
                let stem = Path::new(&a.filename).file_stem().and_then(|s| s.to_str()).unwrap_or("foto");
                target = dest.join(format!("{stem} ({i}).{}", a.ext));
                i += 1;
            }
            std::fs::write(&target, &data)?;
            if let Some(v) = a.live_video_id {
                let va = self.asset(v)?;
                let vdata = self.store.read(&va.hash, Codec::parse(&va.codec)?)?;
                std::fs::write(target.with_extension(&va.ext), vdata)?;
            }
            n += 1;
        }
        Ok(n)
    }

    /// Verifica l'integrità di tutti gli originali. Restituisce gli hash corrotti.
    pub fn verify_all(&self) -> Result<Vec<String>> {
        let blobs: Vec<(String, String)> = {
            let db = self.db();
            let mut stmt = db.conn.prepare("SELECT hash, codec FROM blobs")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            rows
        };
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
