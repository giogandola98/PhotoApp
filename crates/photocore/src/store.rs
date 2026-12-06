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
}

impl Codec {
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::Raw => "raw",
            Codec::Zstd => "zstd",
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "raw" => Codec::Raw,
            "zstd" => Codec::Zstd,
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
            let codec = if stored_size == orig_size { Codec::Raw } else { Codec::Zstd };
            return Ok(StoredBlob { hash, codec, orig_size, stored_size, new: false });
        }

        let mut codec = Codec::Raw;
        let mut compressed = None;
        if zstd_worth_trying(ext) {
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
        }
        Ok(StoredBlob { hash, codec: Codec::Raw, orig_size: total, stored_size: total, new })
    }

    /// Restituisce i byte originali, identici a quelli importati.
    pub fn read(&self, hash: &str, codec: Codec) -> Result<Vec<u8>> {
        let raw = fs::read(self.path_for(hash)).with_context(|| format!("blob {hash}"))?;
        match codec {
            Codec::Raw => Ok(raw),
            Codec::Zstd => Ok(zstd::stream::decode_all(&raw[..])?),
        }
    }

    /// Controlla che il blob decodificato corrisponda ancora al suo hash.
    pub fn verify(&self, hash: &str, codec: Codec) -> Result<bool> {
        let data = self.read(hash, codec)?;
        Ok(Self::hash_bytes(&data) == hash)
    }

    fn write_atomic(&self, dest: &Path, payload: &[u8]) -> Result<()> {
        let dir = dest.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(payload)?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(dest) {
            Ok(_) => Ok(()),
            // Un altro thread ha scritto lo stesso contenuto nel frattempo: va bene.
            Err(_) if dest.exists() => Ok(()),
            Err(e) => Err(e.error.into()),
        }
    }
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
