//! Archivio dei file originali, indirizzato per contenuto.
//!
//! Ogni originale è identificato dall'hash BLAKE3 dei suoi byte *originali*.
//! Su disco può essere salvato con un codec diverso (es. zstd), ma solo se la
//! decodifica ridà esattamente gli stessi byte: viene verificato prima di
//! confermare la scrittura. Due file identici occupano spazio una volta sola.

use crate::tr;
use anyhow::{bail, Context, Result};
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

/// Codec con cui un blob è salvato su disco. Il nome è persistito nel DB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// Byte originali così come sono.
    Raw,
    /// Compressione zstd generica (lossless).
    Zstd,
    /// JPEG ricompresso in JPEG XL con dati di ricostruzione: il JPEG
    /// originale si riottiene identico bit per bit (~20% più piccolo).
    JxlJpeg,
}

impl Codec {
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::Raw => "raw",
            Codec::Zstd => "zstd",
            Codec::JxlJpeg => "jxl",
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "raw" => Codec::Raw,
            "zstd" => Codec::Zstd,
            "jxl" => Codec::JxlJpeg,
            other => bail!(tr!(UnknownCodec, codec = other)),
        })
    }
}

/// Stato di un blob già su disco (vedi `BlobStore::existing`).
struct Existing {
    present: bool,
    codec: Option<Codec>,
}

/// Risultato del salvataggio di un blob.
#[derive(Debug, Clone)]
pub struct StoredBlob {
    pub hash: String,
    pub codec: Codec,
    pub orig_size: u64,
    pub stored_size: u64,
    /// false se il contenuto era già presente (deduplicato).
    pub new: bool,
}

/// Formati su cui una compressione generica tende a rendere qualcosa
/// (dati non compressi o compressi male). Per JPEG/HEIC/video non conviene.
pub fn zstd_worth_trying(ext: &str) -> bool {
    matches!(
        ext,
        "tif" | "tiff" | "dng" | "nef" | "nrw" | "arw" | "srf" | "sr2" | "orf" | "rw2"
            | "pef" | "raf" | "cr2" | "crw" | "srw" | "3fr" | "iiq" | "erf" | "kdc"
            | "dcr" | "mrw" | "raw" | "rwl" | "x3f" | "bmp" | "psd"
    )
}

/// Riconosce il codec di un blob già scritto dai primi byte.
pub fn detect_codec(path: &Path) -> Result<Codec> {
    let mut head = [0u8; 12];
    let n = File::open(path)?.read(&mut head)?;
    let h = &head[..n];
    Ok(if h.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        Codec::Zstd
    } else if h.starts_with(&[0, 0, 0, 0x0C, b'J', b'X', b'L', b' ']) || h.starts_with(&[0xFF, 0x0A]) {
        Codec::JxlJpeg
    } else {
        Codec::Raw
    })
}

fn is_jpeg(data: &[u8], ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "jpe" | "jfif") && data.starts_with(&[0xFF, 0xD8, 0xFF])
}

/// JPEG -> JPEG XL con dati di ricostruzione. `None` se non supportato
/// (es. JPEG CMYK o aritmetici): in quel caso si tiene l'originale.
fn jxl_from_jpeg(data: &[u8]) -> Option<Vec<u8>> {
    let mut enc = jpegxl_rs::encoder_builder()
        .use_container(true)
        .uses_original_profile(true)
        .build()
        .ok()?;
    enc.encode_jpeg(data).ok()
}

fn jpeg_from_jxl(data: &[u8]) -> Result<Vec<u8>> {
    let dec = jpegxl_rs::decoder_builder().build().map_err(|e| anyhow::anyhow!("jxl: {e}"))?;
    match dec.reconstruct(data).map_err(|e| anyhow::anyhow!("jxl: {e}"))? {
        (_, jpegxl_rs::decode::Data::Jpeg(j)) => Ok(j),
        _ => bail!(tr!(JxlNoReconstruction)),
    }
}

/// Risparmio minimo (frazione) perché valga la pena tenere la versione compressa.
const MIN_SAVING: f64 = 0.03;
const ZSTD_LEVEL: i32 = 12;

pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    /// Tutti i file di originali presenti su disco: (hash, percorso).
    /// Ignora i file temporanei di scritture in corso o interrotte.
    pub fn list(&self) -> Vec<(String, PathBuf)> {
        walkdir::WalkDir::new(&self.root)
            .min_depth(2)
            .max_depth(2)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                (name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())).then(|| (name, e.into_path()))
            })
            .collect()
    }

    /// File temporanei rimasti da scritture interrotte (più vecchi di
    /// un'ora): nelle cartelle dei blob e, per le copie in streaming, nella
    /// cartella degli originali stessa.
    pub fn stale_temps(&self) -> Vec<PathBuf> {
        crate::library::stale_temps_in(&self.root, 2)
    }

    pub fn path_for(&self, hash: &str) -> PathBuf {
        self.root.join(&hash[..2]).join(hash)
    }

    pub fn hash_bytes(data: &[u8]) -> String {
        blake3::hash(data).to_hex().to_string()
    }

    /// Salva dei byte già in memoria scegliendo il codec migliore che sia
    /// verificabilmente reversibile. Se il contenuto esiste già non scrive nulla.
    #[cfg(test)]
    pub fn put_bytes(&self, data: &[u8], ext: &str) -> Result<StoredBlob> {
        self.put_bytes_known(data, ext, &|_| None)
    }

    /// Salva dei byte in memoria. `known` dà il codec di un contenuto già in
    /// catalogo: per un doppione (stessa foto da un'altra sorgente) non serve
    /// decodificare il blob per capire com'è salvato. Un file già presente
    /// che il catalogo non conosce (orfano, import interrotto) viene adottato
    /// solo se ridà davvero quei byte; altrimenti si riscrive dalla sorgente.
    pub fn put_bytes_known(&self, data: &[u8], ext: &str, known: &dyn Fn(&str) -> Option<Codec>) -> Result<StoredBlob> {
        let hash = Self::hash_bytes(data);
        let orig_size = data.len() as u64;
        let dest = self.path_for(&hash);
        let existing = self.existing(&hash, &dest, known);
        if let Some(codec) = existing.codec {
            let stored_size = fs::metadata(&dest)?.len();
            return Ok(StoredBlob { hash, codec, orig_size, stored_size, new: false });
        }
        self.store_bytes(data, ext, hash, &dest, existing.present)
    }

    /// Com'è salvato un blob già su disco: dal catalogo se lo conosce,
    /// altrimenti verificandolo. `present` vero e `codec` assente = file con
    /// un contenuto che non corrisponde al suo nome, da sostituire.
    fn existing(&self, hash: &str, dest: &Path, known: &dyn Fn(&str) -> Option<Codec>) -> Existing {
        if !dest.exists() {
            return Existing { present: false, codec: None };
        }
        if let Some(codec) = known(hash) {
            return Existing { present: true, codec: Some(codec) };
        }
        let codec = self.identify(hash);
        if codec.is_none() {
            log::warn!("originale {hash} su disco non corrispondente al suo hash: riscritto dalla sorgente");
        }
        Existing { present: true, codec }
    }

    /// Codec con cui è salvato un blob su disco, verificato decodificandolo:
    /// `None` se il file non ridà i byte del suo hash con nessun codec (o non
    /// è leggibile). L'intestazione da sola non basta: un originale può
    /// cominciare per caso con i byte di un formato compresso.
    pub fn identify(&self, hash: &str) -> Option<Codec> {
        let detected = detect_codec(&self.path_for(hash)).ok()?;
        let ok = |c: Codec| self.verify(hash, c).unwrap_or(false);
        if ok(detected) {
            Some(detected)
        } else if detected != Codec::Raw && ok(Codec::Raw) {
            Some(Codec::Raw)
        } else {
            None
        }
    }

    /// Comprime (se conviene e se è reversibile bit per bit) e scrive.
    /// `replace`: al posto di un file esistente con contenuto sbagliato.
    fn store_bytes(&self, data: &[u8], ext: &str, hash: String, dest: &Path, replace: bool) -> Result<StoredBlob> {
        let orig_size = data.len() as u64;
        let mut codec = Codec::Raw;
        let mut compressed = None;
        if is_jpeg(data, ext) {
            if let Some(c) = jxl_from_jpeg(data) {
                if (c.len() as f64) < (orig_size as f64) * (1.0 - MIN_SAVING) {
                    // Verifica bit-exact prima di accettare.
                    if jpeg_from_jxl(&c).map(|b| Self::hash_bytes(&b) == hash).unwrap_or(false) {
                        codec = Codec::JxlJpeg;
                        compressed = Some(c);
                    }
                }
            }
        } else if zstd_worth_trying(ext) {
            let c = zstd::bulk::compress(data, ZSTD_LEVEL)?;
            if (c.len() as f64) < (orig_size as f64) * (1.0 - MIN_SAVING) {
                // Verifica bit-exact prima di accettare.
                let back = zstd::bulk::decompress(&c, data.len())?;
                if Self::hash_bytes(&back) == hash {
                    codec = Codec::Zstd;
                    compressed = Some(c);
                }
            }
        }

        let payload: &[u8] = compressed.as_deref().unwrap_or(data);
        self.write_atomic(dest, payload, replace)?;
        Ok(StoredBlob { hash, codec, orig_size, stored_size: payload.len() as u64, new: true })
    }

    /// Copia un file in un temporaneo nella cartella degli originali
    /// calcolandone l'hash, senza caricarlo in memoria.
    fn stream_to_temp(&self, src: &Path) -> Result<(tempfile::NamedTempFile, String, u64)> {
        let mut hasher = blake3::Hasher::new();
        let mut reader = BufReader::with_capacity(1 << 20, File::open(src)?);
        let mut buf = vec![0u8; 1 << 20];
        let tmp = tempfile::NamedTempFile::new_in(&self.root)?;
        let mut total = 0u64;
        {
            let mut out = std::io::BufWriter::with_capacity(1 << 20, tmp.as_file());
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])?;
                total += n as u64;
            }
            out.flush()?;
        }
        Ok((tmp, hasher.finalize().to_hex().to_string(), total))
    }

    /// Porta al suo posto un originale copiato in streaming.
    fn persist_streamed(&self, tmp: tempfile::NamedTempFile, dest: &Path, replace: bool) -> Result<()> {
        let dir = dest.parent().context("blob")?;
        fs::create_dir_all(dir)?;
        sync_file(tmp.as_file())?;
        if replace {
            // Contenuto sbagliato al posto giusto: si sostituisce.
            tmp.persist(dest).context("persist blob")?;
        } else {
            match persist_new(tmp, dest) {
                Ok(()) => {}
                // Un altro thread ha scritto lo stesso contenuto nel frattempo: va bene.
                Err(_) if dest.exists() => {}
                Err(e) => return Err(e).context("persist blob"),
            }
        }
        sync_dir(dir);
        Ok(())
    }

    /// Salva un file grande (video) in streaming, senza ricompressione; se
    /// il contenuto c'è già, `known` dà il codec con cui era stato salvato.
    pub fn put_file_streaming_known(&self, src: &Path, known: &dyn Fn(&str) -> Option<Codec>) -> Result<StoredBlob> {
        let (tmp, hash, total) = self.stream_to_temp(src)?;
        let dest = self.path_for(&hash);
        let existing = self.existing(&hash, &dest, known);
        if let Some(codec) = existing.codec {
            // Già presente: com'era stato salvato (es. un TIFF compresso con zstd).
            let stored_size = fs::metadata(&dest)?.len();
            return Ok(StoredBlob { hash, codec, orig_size: total, stored_size, new: false });
        }
        self.persist_streamed(tmp, &dest, existing.present)?;
        Ok(StoredBlob { hash, codec: Codec::Raw, orig_size: total, stored_size: total, new: true })
    }

    /// Riscrive un originale dal file sorgente (riparazione dopo una verifica
    /// fallita), sostituendo quello su disco. `None` se la sorgente non ha
    /// più quel contenuto: in quel caso non si scrive nulla.
    pub fn rewrite_from(&self, src: &Path, ext: &str, hash: &str, streaming: bool) -> Result<Option<StoredBlob>> {
        let dest = self.path_for(hash);
        if streaming {
            let (tmp, got, total) = self.stream_to_temp(src)?;
            if got != hash {
                return Ok(None);
            }
            self.persist_streamed(tmp, &dest, true)?;
            return Ok(Some(StoredBlob { hash: got, codec: Codec::Raw, orig_size: total, stored_size: total, new: true }));
        }
        let data = fs::read(src)?;
        if Self::hash_bytes(&data) != hash {
            return Ok(None);
        }
        self.store_bytes(&data, ext, hash.to_string(), &dest, true).map(Some)
    }

    /// Restituisce i byte originali, identici a quelli importati.
    pub fn read(&self, hash: &str, codec: Codec) -> Result<Vec<u8>> {
        let raw = fs::read(self.path_for(hash)).with_context(|| format!("blob {hash}"))?;
        match codec {
            Codec::Raw => Ok(raw),
            Codec::Zstd => Ok(zstd::stream::decode_all(&raw[..])?),
            Codec::JxlJpeg => jpeg_from_jxl(&raw),
        }
    }

    /// Scrive i byte originali in `out` senza caricarli tutti in memoria
    /// (tranne JPEG XL, che riguarda solo JPEG). Restituisce l'hash di ciò
    /// che è stato scritto, da confrontare con quello atteso.
    pub fn copy_to(&self, hash: &str, codec: Codec, out: &mut dyn Write) -> Result<String> {
        let path = self.path_for(hash);
        let mut hasher = blake3::Hasher::new();
        let mut pump = |r: &mut dyn Read| -> Result<()> {
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = r.read(&mut buf)?;
                if n == 0 {
                    return Ok(());
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])?;
            }
        };
        match codec {
            Codec::Raw => pump(&mut BufReader::new(File::open(&path).with_context(|| format!("blob {hash}"))?))?,
            Codec::Zstd => pump(&mut zstd::stream::read::Decoder::new(File::open(&path).with_context(|| format!("blob {hash}"))?)?)?,
            Codec::JxlJpeg => pump(&mut &self.read(hash, codec)?[..])?,
        }
        Ok(hasher.finalize().to_hex().to_string())
    }

    /// Controlla che il blob decodificato corrisponda ancora al suo hash.
    pub fn verify(&self, hash: &str, codec: Codec) -> Result<bool> {
        Ok(self.copy_to(hash, codec, &mut std::io::sink())? == hash)
    }

    fn write_atomic(&self, dest: &Path, payload: &[u8], replace: bool) -> Result<()> {
        let dir = dest.parent().context("blob")?;
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(payload)?;
        sync_file(tmp.as_file())?;
        if replace {
            tmp.persist(dest)?;
            sync_dir(dir);
            return Ok(());
        }
        match persist_new(tmp, dest) {
            Ok(()) => {
                sync_dir(dir);
                Ok(())
            }
            // Un altro thread ha scritto lo stesso contenuto nel frattempo: va bene.
            Err(_) if dest.exists() => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

impl BlobStore {
    /// Barriera di durabilità per un blocco di import, da chiamare prima di
    /// scrivere il blocco nel catalogo (l'originale deve essere al sicuro
    /// prima della riga che lo registra). Su macOS `fsync` porta i dati solo
    /// fino alla cache del disco: un solo F_FULLFSYNC (file e cartella) la
    /// svuota tutta, per tutti i file del blocco, invece di uno per file
    /// (che costa decine di millisecondi ciascuno). Altrove ogni file è già
    /// stato reso durevole da `sync_all` e questa non fa nulla.
    pub fn durability_barrier(&self, hash: &str) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            let path = self.path_for(hash);
            full_sync(&fs::File::open(&path)?)?;
            if let Some(dir) = path.parent() {
                full_sync(&fs::File::open(dir)?)?;
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = hash;
        Ok(())
    }
}

/// Porta il contenuto di un file fino al supporto fisico, svuotando anche la
/// cache del disco. Su macOS `File::sync_all` della libreria standard usa già
/// F_FULLFSYNC, ma fallisce dove il file system non lo supporta (SMB, NAS,
/// alcuni dischi esterni): lì si ripiega su un `fsync` semplice invece di
/// far fallire l'operazione. Altrove equivale a `sync_all`.
pub fn full_sync(f: &fs::File) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: descrittore valido per tutta la durata della chiamata.
        if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_FULLFSYNC) } != -1 {
            return Ok(());
        }
        sync_file(f)
    }
    #[cfg(not(target_os = "macos"))]
    f.sync_all()
}

/// Come [`full_sync`], partendo dal percorso di un file già chiuso. Su Windows
/// `FlushFileBuffers` richiede un handle aperto in scrittura (in sola lettura
/// dà "Accesso negato", errore 5): lì il file si apre in scrittura.
pub fn full_sync_path(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let f = fs::File::open(path)?;
    #[cfg(not(unix))]
    let f = fs::File::options().write(true).open(path)?;
    full_sync(&f)
}

/// Porta su disco il contenuto di un file appena scritto. Su macOS un
/// `fsync` semplice (vedi [`BlobStore::durability_barrier`] per lo
/// svuotamento della cache del disco); altrove `sync_all`.
fn sync_file(f: &fs::File) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: descrittore valido per tutta la durata della chiamata.
        if unsafe { libc::fsync(f.as_raw_fd()) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    f.sync_all()
}

/// Rende durevole la rinomina appena fatta: senza, un'interruzione di
/// corrente può far sparire il file anche se il catalogo lo registra già.
/// Su Windows le cartelle non si possono aprire così: lì non serve.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = sync_file(&d);
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Sposta il file temporaneo su `dest` senza sovrascrivere un file esistente.
/// La rinomina esclusiva (`renamex_np`/`renameat2` con RENAME_EXCL) non esiste
/// su exFAT, FAT32, NTFS via macFUSE, SMB… (errore 45 "Operation not
/// supported" sui dischi esterni): lì si controlla l'esistenza e si rinomina.
/// La piccola finestra tra controllo e rinomina è innocua per i blob (stesso
/// nome = stesso contenuto) e per l'export (nomi già scelti liberi).
pub(crate) fn persist_new(tmp: tempfile::NamedTempFile, dest: &Path) -> std::io::Result<()> {
    match tmp.persist_noclobber(dest) {
        Ok(_) => Ok(()),
        Err(e) if exclusive_rename_unsupported(&e.error) && !dest.exists() => e.file.persist(dest).map(|_| ()).map_err(|e| e.error),
        Err(e) => Err(e.error),
    }
}

fn exclusive_rename_unsupported(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    // ENOTSUP (45 su macOS, 95 su Linux), EINVAL da alcuni driver, ENOSYS.
    matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::InvalidInput)
        || matches!(e.raw_os_error(), Some(45) | Some(95) | Some(22) | Some(38) | Some(78))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_is_bit_exact_and_dedups() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 7) as u8).collect();
        let a = store.put_bytes(&data, "tiff").unwrap();
        assert_eq!(a.codec, Codec::Zstd);
        assert!(a.new);
        assert!(a.stored_size < a.orig_size / 10);
        let b = store.put_bytes(&data, "tiff").unwrap();
        assert_eq!(a.hash, b.hash);
        assert!(!b.new);
        assert_eq!(store.read(&a.hash, a.codec).unwrap(), data);
        assert!(store.verify(&a.hash, a.codec).unwrap());
    }

    #[test]
    fn jpeg_to_jxl_is_bit_exact() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        // JPEG di prova con contenuto realistico (gradienti + rumore).
        let img = image::RgbImage::from_fn(640, 480, |x, y| {
            let n = ((x * 7919 + y * 104729) % 97) as u8;
            image::Rgb([(x / 3) as u8 ^ n, (y / 2) as u8, ((x + y) / 4) as u8])
        });
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90).encode_image(&img).unwrap();
        let a = store.put_bytes(&jpeg, "jpg").unwrap();
        assert_eq!(a.codec, Codec::JxlJpeg, "il JPEG dovrebbe essere ricompresso");
        assert!(a.stored_size < a.orig_size);
        assert_eq!(store.read(&a.hash, a.codec).unwrap(), jpeg);
        // Rilevamento del codec su un blob già presente.
        assert_eq!(store.put_bytes(&jpeg, "jpg").unwrap().codec, Codec::JxlJpeg);
    }

    #[test]
    fn unknown_existing_blob_is_verified_before_adoption() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 7) as u8).collect();
        let hash = BlobStore::hash_bytes(&data);
        // Al posto giusto c'è un file con un contenuto sbagliato (scrittura
        // interrotta, settore rovinato): non va adottato.
        let path = store.path_for(&hash);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"spazzatura").unwrap();
        let b = store.put_bytes(&data, "tiff").unwrap();
        assert!(b.new, "riscritto, quindi da verificare e registrare come nuovo");
        assert_eq!(b.codec, Codec::Zstd);
        assert_eq!(store.read(&hash, b.codec).unwrap(), data);

        // Un blob corretto ma sconosciuto al catalogo si adotta col suo codec.
        let again = store.put_bytes(&data, "tiff").unwrap();
        assert!(!again.new);
        assert_eq!(again.codec, Codec::Zstd);

        // Un originale non compresso che comincia con la firma di zstd resta Raw.
        let mut tricky = vec![0x28, 0xB5, 0x2F, 0xFD];
        tricky.extend((0..5000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8));
        let h = BlobStore::hash_bytes(&tricky);
        let p = store.path_for(&h);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &tricky).unwrap();
        assert_eq!(store.identify(&h), Some(Codec::Raw));
        let b = store.put_bytes(&tricky, "bin").unwrap();
        assert_eq!((b.new, b.codec), (false, Codec::Raw));

        // Lo stesso per i file copiati in streaming.
        let src = dir.path().join("video.mov");
        std::fs::write(&src, &data).unwrap();
        std::fs::write(&path, b"ancora sbagliato").unwrap();
        let b = store.put_file_streaming_known(&src, &|_| None).unwrap();
        assert!(b.new && b.codec == Codec::Raw);
        assert!(store.verify(&hash, Codec::Raw).unwrap());
    }

    #[test]
    fn rewrite_from_source_repairs_or_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let src = dir.path().join("a.tif");
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 11) as u8).collect();
        std::fs::write(&src, &data).unwrap();
        let b = store.put_bytes(&data, "tif").unwrap();
        std::fs::write(store.path_for(&b.hash), b"rovinato").unwrap();
        for streaming in [false, true] {
            let r = store.rewrite_from(&src, "tif", &b.hash, streaming).unwrap().unwrap();
            assert!(store.verify(&b.hash, r.codec).unwrap());
        }
        // Sorgente cambiata nel frattempo: niente scrittura, niente orfani.
        std::fs::write(&src, b"altro").unwrap();
        let before = store.list().len();
        assert!(store.rewrite_from(&src, "tif", &b.hash, true).unwrap().is_none());
        assert!(store.rewrite_from(&src, "tif", &b.hash, false).unwrap().is_none());
        assert_eq!(store.list().len(), before);
    }

    #[test]
    fn full_sync_works_on_files_and_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x");
        std::fs::write(&f, b"1").unwrap();
        full_sync_path(&f).unwrap();
        // Le cartelle si possono aprire e sincronizzare solo su Unix.
        #[cfg(unix)]
        full_sync(&File::open(dir.path()).unwrap()).unwrap();
    }

    #[test]
    fn incompressible_stays_raw() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let data: Vec<u8> =
            (0..50_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let a = store.put_bytes(&data, "jpg").unwrap();
        assert_eq!(a.codec, Codec::Raw);
        assert_eq!(store.read(&a.hash, a.codec).unwrap(), data);
    }
}
