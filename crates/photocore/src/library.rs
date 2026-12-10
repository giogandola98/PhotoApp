//! Una libreria è una cartella autosufficiente (spostabile su un disco esterno):
//!
//! ```text
//! Foto.photoapp/
//!   library.db          catalogo SQLite
//!   originals/ab/<hash> originali (eventualmente compressi lossless)
//!   cache/thumbs/…      miniature, rigenerabili
//!   cache/previews/…    anteprime grandi, rigenerabili
//! ```

use crate::tr;
use crate::db::{AssetDetail, Db};
use crate::edits::{self, Adjustments};
use crate::import::Progress;
use crate::meta::Kind;
use crate::store::{BlobStore, Codec};
use crate::thumbs;
use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use crate::faces::{self, FaceModels};
use image::RgbImage;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    /// Anteprime grandi create da quando la libreria è aperta: ogni tanto
    /// si controlla lo spazio della loro cache.
    previews_made: AtomicUsize,
}

/// File su disco con i byte originali; se temporaneo viene cancellato al drop.
pub struct Materialized {
    pub path: PathBuf,
    _tmp: Option<tempfile::TempPath>,
}

/// Spazio massimo della cache delle anteprime grandi (si rigenerano).
pub const PREVIEW_CACHE_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// Ogni quante anteprime nuove si controlla lo spazio della loro cache.
const PREVIEW_TRIM_EVERY: usize = 200;

/// Copie di lavoro degli editor esterni non usate da tanto (e senza
/// modifiche recenti) vengono tolte: si ricreano quando servono.
pub const EDIT_COPY_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(14 * 86_400);

/// File temporanei più vecchi di così sono resti di operazioni interrotte.
const STALE_TEMP_SECS: u64 = 3600;

/// Etichetta del backup fatto prima del ripristino di un altro (nome dei
/// file su disco: non va cambiata).
const BACKUP_BEFORE_RESTORE: &str = "prima-del-ripristino";

impl Library {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(root.join("cache"))?;
        let path = root.join("library.db");
        let db = Db::open(&path).context(tr!(OpeningCatalog))?;
        // Prima di ogni altra attività (nessun lettore ancora aperto): un
        // catalogo con molto spazio libero dopo grandi eliminazioni si compatta.
        match db.vacuum_if_fragmented() {
            Ok(true) => log::info!("catalogo compattato"),
            Ok(false) => {}
            Err(e) => log::warn!("compattazione del catalogo non riuscita: {e:#}"),
        }
        let readers = (0..3).map(|_| Db::open_reader(&path).map(Mutex::new)).collect::<Result<_>>()?;
        let store = BlobStore::new(root.join("originals"))?;
        Ok(Self { root, db: Mutex::new(db), readers, store, store_gate: RwLock::new(()), previews_made: AtomicUsize::new(0) })
    }

    fn db_path(&self) -> PathBuf {
        self.root.join("library.db")
    }

    /// Backup disponibili, dal più recente: (nome del file, byte).
    pub fn backups(&self) -> Vec<(String, u64)> {
        backups_in(&self.root)
    }

    /// Dati di scatto: per gli elementi importati prima della v2 del catalogo
    /// vengono letti dal file la prima volta che servono, poi ricordati.
    pub fn shot_info(&self, a: &AssetDetail) -> Result<crate::db::ShotInfo> {
        if a.exif_read || a.kind == "video" {
            return Ok(a.shot.clone());
        }
        let m = self.materialize(&a.hash, &a.ext)?;
        let meta = crate::meta::read(&m.path, Kind::parse(&a.kind));
        let s = crate::db::ShotInfo { iso: meta.iso, exposure: meta.exposure, fnumber: meta.fnumber, focal: meta.focal };
        self.db().set_shot_info(a.id, &s)?;
        Ok(s)
    }

    /// Da tenere per tutta la scrittura di un blocco di import.
    pub(crate) fn import_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.store_gate.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Contatore per invalidare le immagini in cache nell'interfaccia.
    pub fn cache_gen(&self) -> Result<i64> {
        self.reader().cache_gen()
    }

    /// Rimette un backup al posto del catalogo. Va chiamato a libreria
    /// chiusa; il catalogo attuale viene conservato tra i backup.
    pub fn restore_backup(root: &Path, name: &str) -> Result<()> {
        let path = root.join("library.db");
        let dir = crate::db::backup_dir(&path);
        // Solo un backup della cartella dei backup, per nome: niente percorsi
        // né altri file.
        if name.contains(['/', '\\']) || !name.starts_with("library-") || !name.ends_with(".db") {
            anyhow::bail!(tr!(InvalidBackup));
        }
        anyhow::ensure!(backups_in(root).iter().any(|(n, _)| n == name), tr!(BackupNotFound, name = name));
        let src = dir.join(name);
        // Il backup deve essere un catalogo leggibile prima di toccare nulla.
        Db::open_reader(&src)?.stats().context(tr!(BackupNotCatalog))?;
        // Il contatore delle cache non deve tornare indietro: le immagini
        // dell'interfaccia sono in cache per id, e gli id del backup possono
        // indicare altri elementi.
        let old_gen = Db::open_reader(&path).and_then(|db| db.cache_gen()).unwrap_or(0);
        // Il catalogo attuale finisce tra i backup. Se è troppo danneggiato
        // per aprirlo, se ne conserva comunque una copia grezza.
        let saved = Db::open(&path).and_then(|db| db.backup(&path, BACKUP_BEFORE_RESTORE));
        if saved.is_err() && path.exists() {
            std::fs::create_dir_all(&dir)?;
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
            std::fs::copy(&path, dir.join(format!("library-{stamp}-danneggiato.db")))?;
            crate::db::prune_backups(&dir);
        }
        let tmp = root.join("library.db.restore");
        std::fs::copy(&src, &tmp)?;
        crate::store::full_sync(&std::fs::File::open(&tmp)?)?;
        for ext in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(root.join(format!("library.db{ext}")));
        }
        std::fs::rename(&tmp, &path)?;
        // I ritagli dei volti sono per id di volto: quelli del backup possono
        // indicare altri volti. Si rigenerano.
        let _ = std::fs::remove_dir_all(root.join("cache/faces"));
        let db = Db::open(&path)?;
        db.bump_cache_gen(old_gen)?;
        db.make_durable(&path)?;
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

    /// Miniatura piccola (lato lungo `thumbs::SMALL_THUMB`): stesso nome della
    /// normale, in un'altra cartella.
    pub fn small_thumb_path(&self, hash: &str) -> PathBuf {
        self.root.join("cache/thumbs-s").join(&hash[..2]).join(format!("{hash}.jpg"))
    }

    pub fn preview_path(&self, hash: &str) -> PathBuf {
        self.root.join("cache/previews").join(&hash[..2]).join(format!("{hash}.jpg"))
    }

    pub fn asset(&self, id: i64) -> Result<AssetDetail> {
        self.reader().asset(id)?.ok_or_else(|| anyhow!(tr!(AssetNotFound, id = id)))
    }

    /// Codec con cui è salvato un originale (Raw se il catalogo non lo conosce).
    pub fn codec_of(&self, hash: &str) -> Result<Codec> {
        Ok(self.reader().blob_codec(hash)?.unwrap_or(Codec::Raw))
    }

    /// Rende disponibile l'originale come file (senza copia se non è compresso).
    pub fn materialize(&self, hash: &str, ext: &str) -> Result<Materialized> {
        let codec = self.codec_of(hash)?;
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
            _ => (a.hash.clone(), a.ext.clone(), Kind::parse(&a.kind), a.orientation),
        }
    }

    /// Percorsi delle miniature di un elemento: quelle "di base" (senza
    /// regolazioni, per hash) e quelle da mostrare (con le regolazioni, se ci
    /// sono, con la loro versione nel nome).
    fn thumb_set(&self, a: &AssetDetail) -> ThumbSet {
        let (hash, ..) = Self::display(a);
        let base_big = self.thumb_path(&hash);
        let base_small = self.small_thumb_path(&hash);
        let adj = a.adjustments.as_deref().and_then(|j| Adjustments::parse(j).map(|x| (edits::version(j), x)));
        let (big, small, adj) = match adj {
            Some((ver, adj)) => {
                let name = format!("{hash}-{ver}.jpg");
                (base_big.with_file_name(&name), base_small.with_file_name(&name), Some(adj))
            }
            None => (base_big.clone(), base_small.clone(), None),
        };
        ThumbSet { hash, base_big, base_small, big, small, adj }
    }

    /// Miniatura piccola (lato lungo `thumbs::SMALL_THUMB`): per le celle
    /// piccole della griglia, 4 volte meno pixel.
    pub fn thumbnail_small(&self, id: i64) -> Result<PathBuf> {
        self.thumb_for(id, true)
    }

    /// Percorso della miniatura, generandola se manca. Se la foto ha
    /// regolazioni, la miniatura le riflette.
    pub fn thumbnail(&self, id: i64) -> Result<PathBuf> {
        self.thumb_for(id, false)
    }

    /// Le due miniature (normale e piccola) nascono sempre insieme, dalla
    /// stessa immagine in memoria.
    fn thumb_for(&self, id: i64, small: bool) -> Result<PathBuf> {
        let a = self.asset(id)?;
        let t = self.thumb_set(&a);
        let want = if small { &t.small } else { &t.big };
        if thumbs::usable(want) {
            return Ok(want.clone());
        }
        // Manca solo la piccola (miniature fatte da versioni precedenti):
        // si ricava dalla normale.
        if small && thumbs::usable(&t.big) {
            thumbs::save_small(&image::open(&t.big)?, &t.small)?;
            return Ok(t.small);
        }
        let base = if thumbs::usable(&t.base_big) {
            image::open(&t.base_big)?
        } else {
            // Un file che non si riesce a decodificare (video rotto, formato
            // senza ffmpeg) non va ritentato a ogni scorrimento: ogni tentativo
            // può tenere occupato un thread fino al timeout dello strumento.
            if thumbs::recently_failed(&t.base_big) {
                anyhow::bail!(tr!(ThumbUnavailable));
            }
            let img = self.render_display(&a, thumbs::THUMB_SIZE).inspect_err(|_| thumbs::mark_failed(&t.base_big))?;
            thumbs::save_thumb_pair(&img, &t.base_big, &t.base_small)?;
            img
        };
        match &t.adj {
            None => {
                if !thumbs::usable(&t.base_small) {
                    thumbs::save_small(&base, &t.base_small)?;
                }
            }
            Some(adj) => self.write_adjusted_thumbs(&t, &base, adj)?,
        }
        Ok(want.clone())
    }

    /// Miniature con le regolazioni (dalla miniatura di base già in memoria),
    /// eliminando quelle di versioni precedenti delle regolazioni.
    fn write_adjusted_thumbs(&self, t: &ThumbSet, base: &image::DynamicImage, adj: &Adjustments) -> Result<()> {
        let out = image::DynamicImage::ImageRgb8(edits::apply(base, adj));
        thumbs::save_thumb_pair(&out, &t.big, &t.small)?;
        self.remove_adjusted_thumbs(&t.hash, &[&t.big, &t.small]);
        Ok(())
    }

    /// Elimina le miniature con regolazioni (`<hash>-<versione>.jpg`) di un
    /// contenuto, tranne quelle in `keep`.
    fn remove_adjusted_thumbs(&self, hash: &str, keep: &[&PathBuf]) {
        let prefix = format!("{hash}-");
        for dir in [self.thumb_path(hash), self.small_thumb_path(hash)].iter().filter_map(|p| p.parent()) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let n = e.file_name();
                let n = n.to_string_lossy();
                if n.starts_with(&prefix) && n.ends_with(".jpg") && !keep.contains(&&e.path()) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    /// Salva (o toglie, con `None`) le regolazioni di un elemento. Togliendole
    /// si eliminano anche le miniature che le riflettevano.
    pub fn set_adjustments(&self, id: i64, json: Option<&str>) -> Result<()> {
        self.db().set_adjustments(id, json)?;
        if json.is_none() {
            let a = self.asset(id)?;
            let (hash, ..) = Self::display(&a);
            self.remove_adjusted_thumbs(&hash, &[]);
        }
        Ok(())
    }

    /// Immagine da mostrare (versione modificata se c'è) ridotta a lato `max`.
    fn render_display(&self, a: &AssetDetail, max: u32) -> Result<image::DynamicImage> {
        let (hash, ext, kind, orientation) = Self::display(a);
        let m = self.materialize(&hash, &ext)?;
        thumbs::render(&m.path, kind, &ext, orientation, max)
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
        if thumbs::usable(&dest) {
            return Ok(Some(dest));
        }
        let m = self.materialize(&hash, &ext)?;
        let img = thumbs::render(&m.path, kind, &ext, orientation, thumbs::PREVIEW_SIZE)?;
        thumbs::save_jpeg(&img, &dest, thumbs::PREVIEW_QUALITY)?;
        self.preview_made();
        Ok(Some(dest))
    }

    /// Conta un'anteprima nuova e ogni tanto riporta la cache entro il limite.
    fn preview_made(&self) {
        if (self.previews_made.fetch_add(1, Ordering::Relaxed) + 1).is_multiple_of(PREVIEW_TRIM_EVERY) {
            self.trim_previews(PREVIEW_CACHE_MAX);
        }
    }

    /// Byte da mostrare nel visualizzatore quando il formato è nativo.
    pub fn display_bytes(&self, id: i64) -> Result<(Vec<u8>, String)> {
        let a = self.asset(id)?;
        let (hash, ext, _, _) = Self::display(&a);
        Ok((self.store.read(&hash, self.codec_of(&hash)?)?, ext))
    }

    /// Scrive l'originale di un elemento in un file nuovo, identico bit per
    /// bit (verificato con l'hash del catalogo). Non sovrascrive mai: se il
    /// file esiste già è un errore.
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
                    _ => Err(anyhow!(tr!(ExportMismatch, name = a.filename))),
                }
            }
        }
    }

    /// Elimina definitivamente: catalogo, originali non più usati, miniature,
    /// anteprime e ritagli dei volti. Restituisce (elementi eliminati, byte
    /// liberati sul disco).
    pub fn purge(&self, ids: &[i64]) -> Result<(usize, u64)> {
        if ids.is_empty() {
            return Ok((0, 0));
        }
        let _gate = self.store_gate.write().unwrap_or_else(|e| e.into_inner());
        let purged = {
            let db = self.db();
            let purged = db.purge(ids)?;
            if purged.ids.is_empty() {
                return Ok((0, 0));
            }
            db.bump_cache_gen(0)?;
            // Prima il catalogo, durevole sul disco, poi i file: un'interruzione
            // (anche di corrente) lascia al massimo file orfani, mai voci del
            // catalogo senza originale.
            db.make_durable(&self.db_path())?;
            purged
        };
        // Copie di lavoro per gli editor esterni (per id).
        for id in &purged.ids {
            let _ = std::fs::remove_dir_all(self.root.join("cache/edit").join(id.to_string()));
        }
        self.remove_face_crops(&purged.faces);
        let mut bytes = 0;
        for (hash, size) in &purged.freed {
            if std::fs::remove_file(self.store.path_for(hash)).is_ok() {
                bytes += size;
            }
            let _ = std::fs::remove_file(self.preview_path(hash));
        }
        // Miniature (normali e piccole, con le versioni delle regolazioni e i
        // segni di errore): una sola lettura per cartella, non una per hash.
        let mut by_dir: std::collections::HashMap<&str, std::collections::HashSet<&str>> = std::collections::HashMap::new();
        for (hash, _) in &purged.freed {
            by_dir.entry(&hash[..2]).or_default().insert(hash.as_str());
        }
        for (prefix, hashes) in by_dir {
            for cache in ["cache/thumbs", "cache/thumbs-s"] {
                for e in std::fs::read_dir(self.root.join(cache).join(prefix)).into_iter().flatten().flatten() {
                    let n = e.file_name();
                    let n = n.to_string_lossy();
                    // Nomi: "<hash>.jpg", "<hash>-<versione>.jpg", "<hash>-failed".
                    let stem = n.split(['.', '-']).next().unwrap_or("");
                    if hashes.contains(&stem) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
        Ok((purged.ids.len(), bytes))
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
    /// (date e posizione si rileggono dai file). Restituisce l'esito
    /// dell'import, che è protetto come gli altri (backup e verifica). Gli
    /// orfani di tipo non riconosciuto restano dove sono e sono contati tra
    /// gli errori (`unrecognized`).
    pub fn recover_orphans(&self, cancel: &AtomicBool, on_progress: &mut dyn FnMut(&Progress)) -> Result<Progress> {
        let dir = tempfile::tempdir_in(self.root.join("cache"))?;
        let mut seed = Progress::default();
        for (hash, _) in self.orphans()? {
            if cancel.load(Ordering::Relaxed) {
                let p = Progress { cancelled: true, phase: tr!(PhaseDone).into(), ..Default::default() };
                on_progress(&p);
                return Ok(p);
            }
            let short = &hash[..12];
            match self.materialize_orphan(&hash, dir.path()) {
                Ok(true) => {}
                Ok(false) => {
                    seed.unrecognized += 1;
                    seed.fail(tr!(OrphanUnrecognized, name = short));
                }
                Err(e) => seed.fail(format!("{short}: {e:#}")),
            }
        }
        seed.total = seed.failed;
        seed.done = seed.failed;
        crate::import::import_folder_as(self, dir.path(), &dir.path().display().to_string(), seed, cancel, on_progress)
    }

    /// Copia un orfano in `dir` con un nome e un'estensione riconoscibili.
    /// Falso se il tipo di file non si riconosce.
    fn materialize_orphan(&self, hash: &str, dir: &Path) -> Result<bool> {
        use std::io::{Read, Write};
        let src = self.store.path_for(hash);
        // Il contenuto potrebbe non corrispondere più al nome (file rovinato):
        // in quel caso si recupera quello che c'è, così com'è.
        let codec = self.store.identify(hash).unwrap_or(Codec::Raw);
        let head = |p: &Path| -> Result<Vec<u8>> {
            let mut head = vec![0u8; 8192];
            let n = std::fs::File::open(p)?.read(&mut head)?;
            head.truncate(n);
            Ok(head)
        };
        let named = |ext: &str| dir.join(format!("recuperato-{}.{ext}", &hash[..12]));
        if codec == Codec::Raw {
            let Some(ext) = sniff_ext(&head(&src)?) else { return Ok(false) };
            // Copia (su APFS un clone, senza spazio in più), mai un
            // collegamento al file dell'archivio.
            std::fs::copy(&src, named(ext))?;
            return Ok(true);
        }
        // Compresso: decodifica in streaming verso un file, mai tutto in memoria.
        let tmp = dir.join(format!(".{hash}"));
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            self.store.copy_to(hash, codec, &mut w)?;
            w.flush()?;
        }
        match sniff_ext(&head(&tmp)?) {
            Some(ext) => std::fs::rename(&tmp, named(ext))?,
            None => {
                std::fs::remove_file(&tmp)?;
                return Ok(false);
            }
        }
        Ok(true)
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
        let (tn, tb) = remove_all(self.store.stale_temps());
        Ok((n + tn, bytes + tb))
    }

    /// Rilegge tutti gli originali e restituisce gli hash di quelli che non
    /// corrispondono più (in ordine). `cancel` interrompe (si restituisce
    /// quanto trovato); `on_progress(fatti, totale)`.
    pub fn verify_originals(&self, cancel: &AtomicBool, on_progress: &(dyn Fn(usize, usize) + Sync)) -> Result<Vec<String>> {
        use rayon::prelude::*;
        let blobs = self.reader().blobs()?;
        let total = blobs.len();
        let count = AtomicUsize::new(0);
        on_progress(0, total);
        let mut bad: Vec<String> = blobs
            .par_iter()
            .filter(|(h, c)| {
                if cancel.load(Ordering::Relaxed) {
                    return false;
                }
                let ok = Codec::parse(c).and_then(|c| self.store.verify(h, c)).unwrap_or(false);
                on_progress(count.fetch_add(1, Ordering::Relaxed) + 1, total);
                !ok
            })
            .map(|(h, _)| h.clone())
            .collect();
        bad.sort();
        Ok(bad)
    }

    // ---- Volti ----

    fn face_crop_path(&self, face: i64) -> PathBuf {
        self.root.join("cache/faces").join(format!("{:02x}", face & 0xff)).join(format!("{face}.jpg"))
    }

    /// Analizza le foto non ancora esaminate, a blocchi, finché non finiscono
    /// o `cancel` diventa vero. Il raggruppamento in persone procede insieme:
    /// lo stato (centri delle persone, gruppi in attesa) resta in memoria e
    /// riceve solo i volti nuovi di ogni blocco. Se non c'è nulla da
    /// analizzare non carica nulla. `on_progress(analizzate, totale)`.
    pub fn scan_faces(
        &self,
        models: &FaceModels,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(i64, i64),
    ) -> Result<()> {
        use rayon::prelude::*;
        let version = faces::ANALYSIS_VERSION;
        // Tutto già analizzato: i volti senza persona sono già stati
        // raggruppati alla fine dell'analisi che li ha trovati.
        if self.reader().faces_pending(version, 1)?.is_empty() {
            return Ok(());
        }
        let edits_at_start = self.db().person_edits();
        // Metà dei core: l'app deve restare reattiva.
        let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(1));
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|i| format!("faces-{i}")).build()?;
        // Conteggio una volta sola, poi in memoria.
        let (mut done, mut total) = self.reader().faces_progress(version)?;
        on_progress(done, total);
        let mut cl = faces::Clusterer::new(self.reader().person_sums()?, faces::SAME_PERSON, faces::MIN_GROUP);
        for (id, v) in self.reader().unassigned_faces()? {
            cl.add(id, &v);
        }
        self.apply_clusterer(&mut cl)?;
        while !cancel.load(Ordering::Relaxed) {
            let ids = self.reader().faces_pending(version, FACES_BATCH)?;
            if ids.is_empty() {
                break;
            }
            let results: Vec<(i64, Option<Result<FacesFound>>)> = pool.install(|| {
                ids.par_iter()
                    .map(|&id| {
                        // Annullando, le foto non ancora iniziate si saltano.
                        if cancel.load(Ordering::Relaxed) {
                            return (id, None);
                        }
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.analyze_faces(id, models)))
                            .unwrap_or_else(|_| Err(anyhow!(tr!(InternalError))));
                        (id, Some(r))
                    })
                    .collect()
            });
            // Tutto il blocco in un solo commit (uno per foto costa un
            // fsync ciascuno); ritagli e raggruppamento dopo, senza il catalogo.
            let mut saved: Vec<(Vec<i64>, Vec<RgbImage>, Vec<faces::Face>)> = Vec::new();
            let mut removed: Vec<i64> = Vec::new();
            {
                let db = self.db();
                db.atomic(|| {
                    for (id, r) in results {
                        match r {
                            None => continue,
                            Some(Ok((found, crops))) => {
                                let (face_ids, gone) = db.save_faces(id, version, &found)?;
                                removed.extend(gone);
                                saved.push((face_ids, crops, found));
                            }
                            Some(Err(err)) => {
                                log::warn!("volti: elemento {id} non analizzabile: {err:#}");
                                db.mark_faces_done(id, version)?;
                            }
                        }
                        done += 1;
                    }
                    Ok(())
                })?;
            }
            self.remove_face_crops(&removed);
            for (face_ids, crops, found) in saved {
                for ((fid, crop), f) in face_ids.iter().zip(crops).zip(&found) {
                    let _ = thumbs::save_jpeg(&image::DynamicImage::ImageRgb8(crop), &self.face_crop_path(*fid), FACE_QUALITY);
                    cl.add(*fid, &f.embedding);
                }
            }
            // Foto importate nel frattempo: il totale cresce con loro.
            total = total.max(done);
            on_progress(done, total);
            // Le persone compaiono mentre l'analisi procede.
            self.apply_clusterer(&mut cl)?;
        }
        // Passata completa solo se nel frattempo l'utente ha cambiato persone
        // o volti (unioni, nomi, correzioni): i centri in memoria non valgono più.
        if !cancel.load(Ordering::Relaxed) && self.db().person_edits() != edits_at_start {
            self.cluster_faces()?;
        }
        self.db().optimize();
        Ok(())
    }

    /// Volti di una foto, con il ritaglio di ciascuno.
    fn analyze_faces(&self, id: i64, models: &FaceModels) -> Result<FacesFound> {
        let a = self.asset(id)?;
        let (hash, ext, kind, orientation) = Self::display(&a);
        let m = self.materialize(&hash, &ext)?;
        let img = thumbs::render(&m.path, kind, &ext, orientation, faces::ANALYSIS_SIZE)?.into_rgb8();
        let found = models.analyze(&img)?;
        let crops = found.iter().map(|f| faces::crop_face(&img, f.rect.map(f64::from), FACE_CROP)).collect();
        Ok((found, crops))
    }

    /// Raggruppa in persone i volti che non ne hanno ancora una (passata
    /// completa: centri di tutte le persone e tutti i volti in attesa).
    pub fn cluster_faces(&self) -> Result<()> {
        let mut cl = faces::Clusterer::new(self.reader().person_sums()?, faces::SAME_PERSON, faces::MIN_GROUP);
        for (id, v) in self.reader().unassigned_faces()? {
            cl.add(id, &v);
        }
        self.apply_clusterer(&mut cl)
    }

    /// Scrive nel catalogo quanto il raggruppamento ha deciso finora e
    /// registra nel raggruppamento le persone appena create.
    fn apply_clusterer(&self, cl: &mut faces::Clusterer) -> Result<()> {
        let (assign, ready) = cl.take();
        if assign.is_empty() && ready.is_empty() {
            return Ok(());
        }
        let groups: Vec<Vec<i64>> = ready.iter().map(|g| g.0.clone()).collect();
        let now = chrono::Utc::now().timestamp();
        let created = self.db().apply_clusters(&assign, &groups, now)?;
        for (p, (_, sum)) in created.into_iter().zip(&ready) {
            cl.add_person(p, sum);
        }
        Ok(())
    }

    /// Immagine quadrata di un volto (generata dalla miniatura se manca).
    pub fn face_image(&self, face: i64) -> Result<PathBuf> {
        let dest = self.face_crop_path(face);
        if thumbs::usable(&dest) {
            return Ok(dest);
        }
        let (asset, rect) = self.reader().face_rect(face)?.ok_or_else(|| anyhow!(tr!(FaceNotFound, id = face)))?;
        let a = self.asset(asset)?;
        let (hash, ..) = Self::display(&a);
        let mut thumb = self.thumb_path(&hash);
        if !thumbs::usable(&thumb) {
            thumb = self.thumbnail(asset)?;
        }
        let img = image::open(&thumb)?.into_rgb8();
        let crop = faces::crop_face(&img, rect, FACE_CROP);
        thumbs::save_jpeg(&image::DynamicImage::ImageRgb8(crop), &dest, FACE_QUALITY)?;
        Ok(dest)
    }

    /// Cancella i ritagli in cache di volti eliminati dal catalogo.
    fn remove_face_crops(&self, ids: &[i64]) {
        for &id in ids {
            let _ = std::fs::remove_file(self.face_crop_path(id));
        }
    }

    // ---- Manutenzione ----

    /// Tiene la cache delle anteprime sotto `max_bytes`, eliminando le più
    /// vecchie (si rigenerano quando servono). Restituisce i byte liberati.
    pub fn trim_previews(&self, max_bytes: u64) -> u64 {
        let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = walkdir::WalkDir::new(self.root.join("cache/previews"))
            .min_depth(2)
            .max_depth(2)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| {
                let md = e.metadata().ok()?;
                Some((md.modified().unwrap_or(std::time::UNIX_EPOCH), md.len(), e.into_path()))
            })
            .collect();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        if total <= max_bytes {
            return 0;
        }
        files.sort_by_key(|f| f.0);
        let mut freed = 0;
        for (_, size, path) in files {
            if total <= max_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= size;
                freed += size;
            }
        }
        freed
    }

    /// Elimina i file temporanei lasciati da operazioni interrotte (più
    /// vecchi di un'ora): scritture degli originali, delle cache e dei
    /// backup, cartelle di recupero, catalogo di un ripristino a metà.
    /// Restituisce (file eliminati, byte liberati).
    pub fn sweep_temps(&self) -> (usize, u64) {
        let r = &self.root;
        let mut found = self.store.stale_temps();
        found.extend(stale_temps_in(&r.join("cache"), 1));
        for cache in ["cache/thumbs", "cache/thumbs-s", "cache/previews", "cache/faces", "cache/edit"] {
            found.extend(stale_temps_in(&r.join(cache), 2));
        }
        found.extend(stale_temps_in(&r.join("backups"), 1));
        let restore = r.join("library.db.restore");
        if is_stale(&restore) {
            found.push(restore);
        }
        remove_all(found)
    }

    /// Toglie le copie di lavoro degli editor esterni che nessuno usa da
    /// più di `max_age` (né la copia né i file di modifiche dell'editor
    /// accanto sono cambiati). I file di modifiche restano: riaprendo la foto
    /// nell'editor la copia si ricrea e le modifiche si ritrovano.
    /// Restituisce (copie eliminate, byte liberati).
    pub fn expire_edit_copies(&self, max_age: std::time::Duration) -> (usize, u64) {
        let age = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        let mut old = Vec::new();
        for dir in std::fs::read_dir(self.root.join("cache/edit")).into_iter().flatten().flatten() {
            let files: Vec<PathBuf> = std::fs::read_dir(dir.path())
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
                .collect();
            // Il più recente tra copia e file di modifiche decide.
            let all_old = files.iter().all(|p| age(p).is_some_and(|a| a > max_age));
            if all_old {
                old.extend(files.into_iter().filter(|p| !is_sidecar(p)));
            }
        }
        remove_all(old)
    }

    /// Verifica completa e ricostruzione: rilegge tutti gli originali
    /// (restituisce gli hash di quelli danneggiati), poi rigenera le cache
    /// (miniature normali e piccole, anteprime già presenti, copie di lavoro
    /// degli editor esterni). Ogni file è sostituito al suo posto (scrittura e
    /// rinomina atomica), così la griglia non resta mai senza immagini.
    /// Usa metà dei core; `cancel` interrompe (si restituisce quanto trovato).
    pub fn rebuild(&self, cancel: &AtomicBool, on_progress: &(dyn Fn(RebuildPhase, usize, usize) + Sync)) -> Result<Vec<String>> {
        use rayon::prelude::*;
        let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(1));
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|i| format!("rebuild-{i}")).build()?;

        let bad = pool.install(|| self.verify_originals(cancel, &|d, t| on_progress(RebuildPhase::Verify, d, t)))?;
        if cancel.load(Ordering::Relaxed) {
            return Ok(bad);
        }

        let ids = self.reader().display_ids()?;
        let total = ids.len();
        let count = AtomicUsize::new(0);
        on_progress(RebuildPhase::Caches, 0, total);
        pool.install(|| {
            ids.par_iter().for_each(|&id| {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.regenerate_caches(id)))
                    .unwrap_or_else(|_| Err(anyhow!(tr!(InternalError))));
                if let Err(err) = r {
                    log::warn!("cache dell'elemento {id} non rigenerata: {err:#}");
                }
                let n = count.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_multiple_of(500) {
                    self.trim_previews(PREVIEW_CACHE_MAX);
                }
                on_progress(RebuildPhase::Caches, n, total);
            })
        });
        self.trim_previews(PREVIEW_CACHE_MAX);
        // Le immagini sono state riscritte con gli stessi nomi: l'interfaccia
        // deve rileggerle.
        self.db().bump_cache_gen(0)?;
        Ok(bad)
    }

    /// Rigenera miniature, anteprima (solo se c'era già: le anteprime
    /// nascono quando si apre la foto) e copia di lavoro di un elemento.
    fn regenerate_caches(&self, id: i64) -> Result<()> {
        let a = self.asset(id)?;
        let (hash, ext, kind, _) = Self::display(&a);
        let t = self.thumb_set(&a);
        let preview = self.preview_path(&hash);
        // Una sola decodifica: se serve l'anteprima grande, la miniatura si
        // ricava da lei.
        let rendered = if kind != Kind::Video && !thumbs::browser_native(&ext) && thumbs::usable(&preview) {
            self.render_display(&a, thumbs::PREVIEW_SIZE).and_then(|big| {
                thumbs::save_jpeg(&big, &preview, thumbs::PREVIEW_QUALITY)?;
                Ok(thumbs::downscale(&big, thumbs::THUMB_SIZE))
            })
        } else {
            self.render_display(&a, thumbs::THUMB_SIZE)
        };
        let base = rendered.inspect_err(|_| thumbs::mark_failed(&t.base_big))?;
        thumbs::save_thumb_pair(&base, &t.base_big, &t.base_small)?;
        if let Some(adj) = &t.adj {
            self.write_adjusted_thumbs(&t, &base, adj)?;
        }
        self.refresh_edit_copy(&a)
    }

    /// Cartella e percorso della copia di lavoro di un elemento per gli
    /// editor esterni: `cache/edit/<id>/<nome originale>`.
    fn edit_copy_path(&self, a: &AssetDetail) -> PathBuf {
        let name = Path::new(&a.filename).file_name().map(|n| n.to_owned()).unwrap_or_else(|| format!("{}.{}", a.id, a.ext).into());
        self.root.join("cache/edit").join(a.id.to_string()).join(name)
    }

    /// Copia di lavoro dell'originale per un editor esterno (creata se
    /// manca). L'originale nella libreria non viene mai toccato.
    pub fn edit_copy(&self, id: i64) -> Result<PathBuf> {
        let a = self.asset(id)?;
        let dest = self.edit_copy_path(&a);
        if dest.is_file() {
            // Usata adesso: la scadenza delle copie riparte da qui.
            if let Ok(f) = std::fs::File::options().write(true).open(&dest) {
                let _ = f.set_modified(std::time::SystemTime::now());
            }
        } else {
            self.write_edit_copy(&a, &dest)?;
        }
        Ok(dest)
    }

    /// Copia di lavoro esistente: se non corrisponde più all'originale viene
    /// riscritta.
    fn refresh_edit_copy(&self, a: &AssetDetail) -> Result<()> {
        let path = self.edit_copy_path(a);
        if !path.is_file() {
            return Ok(());
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(std::fs::File::open(&path)?)?;
        if hasher.finalize().to_hex().as_str() == a.hash {
            return Ok(());
        }
        self.write_edit_copy(a, &path)
    }

    /// Scrive la copia di lavoro in modo atomico e verificato. Un originale
    /// non compresso si clona (su APFS non occupa spazio finché l'editor non
    /// lo modifica); mai un collegamento al file dell'archivio, che l'editor
    /// potrebbe modificare.
    fn write_edit_copy(&self, a: &AssetDetail, dest: &Path) -> Result<()> {
        let dir = dest.parent().context("cache/edit")?;
        std::fs::create_dir_all(dir)?;
        let codec = Codec::parse(&a.codec)?;
        if codec == Codec::Raw {
            // `std::fs::copy` clona solo verso un file che non esiste ancora.
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let tmp = dir.join(format!(".tmp-edit-{}-{nanos}", std::process::id()));
            let res = (|| -> Result<()> {
                std::fs::copy(self.store.path_for(&a.hash), &tmp)?;
                let mut hasher = blake3::Hasher::new();
                hasher.update_reader(std::fs::File::open(&tmp)?)?;
                anyhow::ensure!(hasher.finalize().to_hex().as_str() == a.hash, tr!(WorkingCopyMismatch));
                let f = std::fs::File::options().write(true).open(&tmp)?;
                // Il clone conserva la data dell'originale: la copia nasce adesso.
                f.set_modified(std::time::SystemTime::now())?;
                crate::store::full_sync(&f)?;
                std::fs::rename(&tmp, dest)?;
                Ok(())
            })();
            if res.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            return res;
        }
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        let h = {
            let mut w = std::io::BufWriter::new(tmp.as_file_mut());
            let h = self.store.copy_to(&a.hash, codec, &mut w)?;
            // Lo svuotamento del buffer può fallire (es. disco pieno): va controllato.
            std::io::Write::flush(&mut w)?;
            h
        };
        anyhow::ensure!(h == a.hash, tr!(WorkingCopyMismatch));
        crate::store::full_sync(tmp.as_file())?;
        tmp.persist(dest)?;
        Ok(())
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // Statistiche del pianificatore aggiornate alla chiusura.
        self.db().optimize();
    }
}

/// Backup del catalogo di una libreria, dal più recente: (nome, byte).
fn backups_in(root: &Path) -> Vec<(String, u64)> {
    let dir = crate::db::backup_dir(&root.join("library.db"));
    let mut v: Vec<(String, u64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            (n.starts_with("library-") && n.ends_with(".db") && e.file_type().is_ok_and(|t| t.is_file()))
                .then(|| (n, e.metadata().map(|m| m.len()).unwrap_or(0)))
        })
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v
}

/// Vero per i file (o cartelle) più vecchi di un'ora.
fn is_stale(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|a| a.as_secs() > STALE_TEMP_SECS)
}

/// File e cartelle temporanei vecchi in `dir`, fino a `depth` livelli: i
/// nomi dei temporanei di `tempfile` (`.tmp…`, anche le copie di lavoro) e
/// dei backup in scrittura (`.library-….tmp`).
pub(crate) fn stale_temps_in(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut walk = walkdir::WalkDir::new(dir).min_depth(1).max_depth(depth).into_iter();
    while let Some(entry) = walk.next() {
        let Ok(e) = entry else { continue };
        let n = e.file_name().to_string_lossy();
        let temp = n.starts_with(".tmp") || (n.starts_with(".library-") && n.ends_with(".tmp"));
        if temp {
            if e.file_type().is_dir() {
                // Una cartella temporanea si toglie intera: non si scende.
                walk.skip_current_dir();
            }
            if is_stale(e.path()) {
                out.push(e.into_path());
            }
        }
    }
    out
}

/// Elimina file e cartelle: (quanti, byte liberati).
fn remove_all(paths: Vec<PathBuf>) -> (usize, u64) {
    let mut n = 0;
    let mut bytes = 0;
    for p in paths {
        let (size, ok) = if p.is_dir() {
            let size = walkdir::WalkDir::new(&p).into_iter().flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum();
            (size, std::fs::remove_dir_all(&p).is_ok())
        } else {
            (std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0), std::fs::remove_file(&p).is_ok())
        };
        if ok {
            n += 1;
            bytes += size;
        }
    }
    (n, bytes)
}

/// File di modifiche che un editor salva accanto alla foto (darktable,
/// RawTherapee, Capture One, DxO, ACDSee…): non si eliminano mai da soli.
fn is_sidecar(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(e.to_ascii_lowercase().as_str(), "xmp" | "pp3" | "pp2" | "dop" | "cos" | "arp" | "acr" | "on1")
    })
}

/// Volti trovati in una foto, con il ritaglio di ciascuno.
type FacesFound = (Vec<faces::Face>, Vec<RgbImage>);

/// Foto analizzate per blocco: abbastanza per tenere occupati i thread,
/// abbastanza poche perché l'annullamento sia rapido.
const FACES_BATCH: usize = 64;

/// Fasi della verifica completa della libreria.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildPhase {
    /// Rilettura degli originali.
    Verify,
    /// Rigenerazione di miniature, anteprime e copie di lavoro.
    Caches,
}

/// Miniature di un elemento (vedi `Library::thumb_set`).
struct ThumbSet {
    hash: String,
    base_big: PathBuf,
    base_small: PathBuf,
    big: PathBuf,
    small: PathBuf,
    adj: Option<Adjustments>,
}

/// Lato dei ritagli dei volti (pixel).
const FACE_CROP: u32 = 192;
const FACE_QUALITY: u8 = 85;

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
    if at(0, b"RIFF") && at(8, b"AVI ") {
        return Some("avi");
    }
    if at(0, b"BM") {
        return Some("bmp");
    }
    // Matroska / WebM (EBML): il tipo è scritto nell'intestazione.
    if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        let head = &b[..b.len().min(64)];
        return Some(if head.windows(4).any(|w| w == b"webm") { "webm" } else { "mkv" });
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
    // Sigma (Foveon), Minolta, Canon CRW (CIFF).
    if at(0, b"FOVb") {
        return Some("x3f");
    }
    if at(0, b"\0MRM") {
        return Some("mrw");
    }
    if at(0, b"II\x1a\0") && at(6, b"HEAPCCDR") {
        return Some("crw");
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
    // MPEG-TS delle videocamere (AVCHD .mts/.m2ts: pacchetti di 192 byte con
    // 4 byte di orario prima del byte di sincronia 0x47; .ts: 188 byte).
    let sync = |start: usize, step: usize| (0..3).all(|k| b.get(start + k * step) == Some(&0x47));
    if sync(4, 192) || sync(0, 188) {
        return Some("mts");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_videos_and_old_raws() {
        let mut avi = b"RIFF\0\0\0\0AVI LIST".to_vec();
        avi.resize(64, 0);
        assert_eq!(sniff_ext(&avi), Some("avi"));
        let mut webm = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x82, 0x84];
        webm.extend_from_slice(b"webm");
        assert_eq!(sniff_ext(&webm), Some("webm"));
        let mut mkv = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x82, 0x88];
        mkv.extend_from_slice(b"matroska");
        assert_eq!(sniff_ext(&mkv), Some("mkv"));
        let mut m2ts = vec![0u8; 192 * 3];
        for k in 0..3 {
            m2ts[4 + k * 192] = 0x47;
        }
        assert_eq!(sniff_ext(&m2ts), Some("mts"));
        let mut ts = vec![0u8; 188 * 3];
        for k in 0..3 {
            ts[k * 188] = 0x47;
        }
        assert_eq!(sniff_ext(&ts), Some("mts"));
        assert_eq!(sniff_ext(b"FOVb\x00\x00\x02\x00"), Some("x3f"));
        assert_eq!(sniff_ext(b"\0MRM\0\0\0\0"), Some("mrw"));
        assert_eq!(sniff_ext(b"II\x1a\0\0\0HEAPCCDR"), Some("crw"));
        assert_eq!(sniff_ext(b"testo qualsiasi"), None);
        // Tutte le estensioni riconosciute sono importabili.
        for ext in ["avi", "webm", "mkv", "mts", "x3f", "mrw", "crw"] {
            assert!(crate::meta::classify(Path::new(&format!("x.{ext}"))).is_some(), "{ext}");
        }
    }

    #[test]
    fn stale_temps_are_found_only_when_old() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir_all(d.join("ab")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
        let mk = |p: PathBuf, aged: bool| {
            std::fs::write(&p, b"x").unwrap();
            if aged {
                std::fs::File::options().write(true).open(&p).unwrap().set_modified(old).unwrap();
            }
            p
        };
        let a = mk(d.join(".tmpAAA"), true);
        let b = mk(d.join("ab/.tmpBBB"), true);
        mk(d.join("ab/.tmpNEW"), false);
        mk(d.join("ab/normale.jpg"), true);
        let c = mk(d.join(".library-20240101-000000-x.tmp"), true);
        let mut found = stale_temps_in(d, 2);
        found.sort();
        let mut want = vec![a, b, c];
        want.sort();
        assert_eq!(found, want);
        assert_eq!(remove_all(found).0, 3);
    }
}
