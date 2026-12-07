//! Archivio dei file originali, indirizzato per contenuto.
//!
//! Ogni originale è identificato dall'hash BLAKE3 dei suoi byte *originali*.
//! Su disco può essere salvato con un codec diverso (es. zstd), ma solo se la
//! decodifica ridà esattamente gli stessi byte: viene verificato prima di
//! confermare la scrittura. Due file identici occupano spazio una volta sola.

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
            other => bail!("codec sconosciuto: {other}"),
        })
    }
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
        _ => bail!("il file JPEG XL non contiene i dati di ricostruzione JPEG"),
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

    /// File temporanei rimasti da scritture interrotte (più vecchi di un'ora).
    pub fn stale_temps(&self) -> Vec<PathBuf> {
        walkdir::WalkDir::new(&self.root)
            .min_depth(2)
            .max_depth(2)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file() && e.file_name().to_string_lossy().starts_with(".tmp"))
            .filter(|e| e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).is_some_and(|a| a.as_secs() > 3600))
            .map(|e| e.into_path())
            .collect()
    }

    pub fn path_for(&self, hash: &str) -> PathBuf {
        self.root.join(&hash[..2]).join(hash)
    }

    pub fn hash_bytes(data: &[u8]) -> String {
        blake3::hash(data).to_hex().to_string()
    }

    /// Salva dei byte già in memoria scegliendo il codec migliore che sia
    /// verificabilmente reversibile. Se il contenuto esiste già non scrive nulla.
    pub fn put_bytes(&self, data: &[u8], ext: &str) -> Result<StoredBlob> {
        let hash = Self::hash_bytes(data);
        let orig_size = data.len() as u64;
        let dest = self.path_for(&hash);
        if dest.exists() {
            let stored_size = fs::metadata(&dest)?.len();
            // Il codec si deduce dal contenuto; se l'intestazione sembra
            // compressa lo si conferma decodificando, così un originale che
            // per caso inizia con quei byte non viene scambiato.
            let mut codec = detect_codec(&dest)?;
            if codec != Codec::Raw && self.copy_to(&hash, codec, &mut std::io::sink()).ok().as_deref() != Some(hash.as_str()) {
                codec = Codec::Raw;
            }
            return Ok(StoredBlob { hash, codec, orig_size, stored_size, new: false });
        }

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
        self.write_atomic(&dest, payload)?;
        Ok(StoredBlob { hash, codec, orig_size, stored_size: payload.len() as u64, new: true })
    }

    /// Salva un file grande (video) in streaming, senza ricompressione.
    pub fn put_file_streaming(&self, src: &Path) -> Result<StoredBlob> {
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
        let hash = hasher.finalize().to_hex().to_string();
        let dest = self.path_for(&hash);
        let new = !dest.exists();
        if new {
            fs::create_dir_all(dest.parent().unwrap())?;
            tmp.as_file().sync_all()?;
            tmp.persist(&dest).context("persist blob")?;
            sync_dir(dest.parent().unwrap());
        }
        Ok(StoredBlob { hash, codec: Codec::Raw, orig_size: total, stored_size: total, new })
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

    fn write_atomic(&self, dest: &Path, payload: &[u8]) -> Result<()> {
        let dir = dest.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(payload)?;
        tmp.as_file().sync_all()?;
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

/// Rende durevole la rinomina appena fatta: senza, un'interruzione di
/// corrente può far sparire il file anche se il catalogo lo registra già.
/// Su Windows le cartelle non si possono aprire così: lì non serve.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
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
