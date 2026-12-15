//! Content-addressed store of the original files.
//!
//! Each original is identified by the BLAKE3 hash of its *original* bytes.
//! On disk it may be saved with a different codec (e.g. zstd), but only if
//! decoding gives back exactly the same bytes: this is verified before the
//! write is committed. Two identical files take up space only once.

use crate::tr;
use anyhow::{bail, Context, Result};
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

/// Codec a blob is saved on disk with. The name is persisted in the DB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// Original bytes as they are.
    Raw,
    /// Generic zstd compression (lossless).
    Zstd,
    /// JPEG recompressed to JPEG XL with reconstruction data: the original
    /// JPEG comes back bit-for-bit identical (~20% smaller).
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

/// Valid hash of an original: 64 lowercase hex digits (BLAKE3).
/// Hashes read from the catalog must be checked before turning them into
/// paths: a tampered or damaged catalog must not be able to point at files
/// outside the store (`../`, absolute paths) nor make whoever takes the
/// first characters panic.
pub fn is_valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What the last verification of an original found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// The content no longer matches its hash (bit rot, broken write).
    Corrupt,
    /// The file could not be read (disk error, missing file, disconnected
    /// disk): says nothing about the content.
    Unreadable,
}

impl Damage {
    /// Name saved in the catalog.
    pub fn as_str(self) -> &'static str {
        match self {
            Damage::Corrupt => "corrupt",
            Damage::Unreadable => "unreadable",
        }
    }
    /// Value saved in the catalog; `None` if unknown (written by a newer
    /// version, or damaged): never taken as "corrupt".
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "corrupt" => Some(Damage::Corrupt),
            "unreadable" => Some(Damage::Unreadable),
            _ => None,
        }
    }

    /// Like [`parse`](Self::parse), but an unknown value counts as
    /// "unreadable": to be checked again, saying nothing about the content.
    pub fn parse_or_unreadable(s: &str) -> Self {
        Self::parse(s).unwrap_or_else(|| {
            log::warn!("unknown damage type in the catalog: {s:?}");
            Damage::Unreadable
        })
    }
}

/// What the catalog knows about an already registered blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownBlob {
    pub codec: Codec,
    /// Size of the file on disk recorded in the catalog.
    pub stored_size: u64,
    /// The last verification found it corrupt or unreadable.
    pub damaged: Option<Damage>,
}

/// State of a blob already on disk (see `BlobStore::existing`).
struct Existing {
    present: bool,
    codec: Option<Codec>,
    /// The catalog knows the blob: if it must be written, it is a repair.
    known: bool,
    /// The catalog marked it corrupt (or with another size), but read again
    /// now it is intact: the mark and the size must be corrected.
    reverified: bool,
}

/// Result of saving a blob.
#[derive(Debug, Clone)]
pub struct StoredBlob {
    pub hash: String,
    pub codec: Codec,
    pub orig_size: u64,
    pub stored_size: u64,
    /// false if the content was already present (deduplicated).
    pub new: bool,
    /// The catalog already knew this content, but the file on disk was
    /// missing or no longer matched: it was rewritten from the source.
    pub repaired: bool,
    /// The catalog marked it corrupt or with another size, but reading it
    /// again found it intact: the mark must be removed and the on-disk size
    /// (`stored_size`) updated in the catalog.
    pub reverified: bool,
}

/// Formats where generic compression tends to gain something (uncompressed
/// or poorly compressed data). Not worth it for JPEG/HEIC/video.
pub fn zstd_worth_trying(ext: &str) -> bool {
    matches!(
        ext,
        "tif"
            | "tiff"
            | "dng"
            | "nef"
            | "nrw"
            | "arw"
            | "srf"
            | "sr2"
            | "orf"
            | "rw2"
            | "pef"
            | "raf"
            | "cr2"
            | "crw"
            | "srw"
            | "3fr"
            | "iiq"
            | "erf"
            | "kdc"
            | "dcr"
            | "mrw"
            | "raw"
            | "rwl"
            | "x3f"
            | "bmp"
            | "psd"
    )
}

/// Detects the codec of an already written blob from its first bytes.
pub fn detect_codec(path: &Path) -> Result<Codec> {
    let mut head = [0u8; 12];
    let n = File::open(path)?.read(&mut head)?;
    let h = &head[..n];
    Ok(if h.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        Codec::Zstd
    } else if h.starts_with(&[0, 0, 0, 0x0C, b'J', b'X', b'L', b' '])
        || h.starts_with(&[0xFF, 0x0A])
    {
        Codec::JxlJpeg
    } else {
        Codec::Raw
    })
}

fn is_jpeg(data: &[u8], ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "jpe" | "jfif") && data.starts_with(&[0xFF, 0xD8, 0xFF])
}

/// JPEG -> JPEG XL with reconstruction data. `None` if unsupported
/// (e.g. CMYK or arithmetic-coded JPEG): then the original is kept.
fn jxl_from_jpeg(data: &[u8]) -> Option<Vec<u8>> {
    let mut enc = jpegxl_rs::encoder_builder()
        .use_container(true)
        .uses_original_profile(true)
        .build()
        .ok()?;
    enc.encode_jpeg(data).ok()
}

fn jpeg_from_jxl(data: &[u8]) -> Result<Vec<u8>> {
    // Decoder creation: an error here (memory, library) says nothing about
    // the content.
    let dec = jpegxl_rs::decoder_builder()
        .build()
        .map_err(|e| anyhow::anyhow!("jxl: {e}"))?;
    match dec.reconstruct(data) {
        Ok((_, jpegxl_rs::decode::Data::Jpeg(j))) => Ok(j),
        Ok(_) => Err(ContentError(tr!(JxlNoReconstruction).to_string()).into()),
        Err(e) => Err(jxl_decode_error(e)),
    }
}

/// JPEG XL decode error. Invalid signature or a stream libjxl rejects
/// (`GenericError`: jpegxl-rs maps every libjxl error to it, so also a
/// corrupt or truncated stream): the content is corrupt. The other errors
/// (decoder creation, internal or usage errors of the library) say nothing
/// about the content.
fn jxl_decode_error(e: jpegxl_rs::DecodeError) -> anyhow::Error {
    use jpegxl_rs::DecodeError;
    match e {
        e @ (DecodeError::InvalidInput | DecodeError::GenericError) => {
            ContentError(format!("jxl: {e}")).into()
        }
        e => anyhow::anyhow!("jxl: {e}"),
    }
}

/// Format or decode error of an original: its bytes are not a valid stream
/// (corrupt), unlike a disk, memory or decoding-library error (see
/// [`is_content_error`]).
#[derive(Debug)]
pub(crate) struct ContentError(pub(crate) String);

impl std::fmt::Display for ContentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ContentError {}

/// zstd messages (see `ZSTD_getErrorName`) that come from the stream's
/// content, not from memory or parameters: the blob is corrupt.
const ZSTD_CONTENT_ERRORS: &[&str] = &[
    "Unknown frame descriptor",
    "Version not supported",
    "Unsupported frame parameter",
    "Data corruption detected",
    "Restored data doesn't match checksum",
    "Header of Literals' block doesn't respect format specification",
    "Dictionary is corrupted",
    "Dictionary mismatch",
    "Src size is incorrect",
];

/// The error reading an original comes from its content (invalid format,
/// corrupt or truncated compressed stream) and not from the disk, memory or
/// decoding library. When in doubt, false: callers treat the original as
/// unreadable, never as corrupt.
pub(crate) fn is_content_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.is::<ContentError>()
            || c.downcast_ref::<std::io::Error>().is_some_and(|io| {
                io.raw_os_error().is_none()
                    && match io.kind() {
                        // zstd: "incomplete frame", the stream ends early.
                        std::io::ErrorKind::UnexpectedEof => true,
                        std::io::ErrorKind::Other => {
                            ZSTD_CONTENT_ERRORS.contains(&io.to_string().as_str())
                        }
                        _ => false,
                    }
            })
    })
}

/// Name (never created) used as the path for invalid hashes.
const INVALID_HASH_PATH: &str = ".invalid-hash";

/// Minimum saving (fraction) for the compressed version to be worth keeping.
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

    /// All original files present on disk: (hash, path).
    /// Ignores temporary files of ongoing or interrupted writes.
    pub fn list(&self) -> Vec<(String, PathBuf)> {
        walkdir::WalkDir::new(&self.root)
            .min_depth(2)
            .max_depth(2)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                is_valid_hash(&name).then(|| (name, e.into_path()))
            })
            .collect()
    }

    /// Temporary files left by interrupted writes (older than an hour): in
    /// the blob folders and, for streamed copies, in the originals folder
    /// itself.
    pub fn stale_temps(&self) -> Vec<PathBuf> {
        crate::library::stale_temps_in(&self.root, 2)
    }

    /// Path of the original with this hash. An invalid hash (see
    /// [`is_valid_hash`]) gives a path inside the store that never exists:
    /// no read or delete can escape the store. Callers that delete must
    /// still check the hash first.
    pub fn path_for(&self, hash: &str) -> PathBuf {
        if !is_valid_hash(hash) {
            return self.root.join(INVALID_HASH_PATH);
        }
        self.root.join(&hash[..2]).join(hash)
    }

    pub fn hash_bytes(data: &[u8]) -> String {
        blake3::hash(data).to_hex().to_string()
    }

    /// Saves bytes already in memory, choosing the best codec that is
    /// verifiably reversible. If the content already exists, writes nothing.
    #[cfg(test)]
    pub fn put_bytes(&self, data: &[u8], ext: &str) -> Result<StoredBlob> {
        self.put_bytes_known(data, ext, &|_| None)
    }

    /// Saves in-memory bytes. `known` gives the codec of content already in
    /// the catalog: for a duplicate (same photo from another source) there is
    /// no need to decode the blob to find out how it is saved. A file already
    /// present that the catalog does not know (orphan, interrupted import) is
    /// adopted only if it really gives back those bytes; otherwise it is
    /// rewritten from the source.
    pub fn put_bytes_known(
        &self,
        data: &[u8],
        ext: &str,
        known: &dyn Fn(&str) -> Option<KnownBlob>,
    ) -> Result<StoredBlob> {
        let hash = Self::hash_bytes(data);
        let orig_size = data.len() as u64;
        let dest = self.path_for(&hash);
        let existing = self.existing(&hash, &dest, known);
        if let Some(codec) = existing.codec {
            let stored_size = fs::metadata(&dest)?.len();
            return Ok(StoredBlob {
                hash,
                codec,
                orig_size,
                stored_size,
                new: false,
                repaired: false,
                reverified: existing.reverified,
            });
        }
        let mut b = self.store_bytes(data, ext, hash, &dest, existing.present)?;
        b.repaired = existing.known;
        Ok(b)
    }

    /// How a blob already on disk is saved: from the catalog if it knows it,
    /// otherwise by verifying it. `present` true and `codec` absent = a file
    /// whose content does not match its name, to be replaced.
    ///
    /// A blob known to the catalog is not read again (too slow on every
    /// import), unless the last verification marked it corrupt or its size
    /// on disk is not the recorded one: then it is verified and, if it does
    /// not match, rewritten from the source at hand. If it does match (e.g.
    /// it was only unreadable because the disk was disconnected during the
    /// verification) the blob is intact: `reverified`.
    fn existing(
        &self,
        hash: &str,
        dest: &Path,
        known: &dyn Fn(&str) -> Option<KnownBlob>,
    ) -> Existing {
        let k = known(hash);
        let Ok(md) = fs::metadata(dest) else {
            return Existing {
                present: dest.exists(),
                codec: None,
                known: k.is_some(),
                reverified: false,
            };
        };
        if let Some(k) = k {
            if k.damaged.is_none() && md.len() == k.stored_size {
                return Existing {
                    present: true,
                    codec: Some(k.codec),
                    known: true,
                    reverified: false,
                };
            }
            if self.verify(hash, k.codec).unwrap_or(false) {
                return Existing {
                    present: true,
                    codec: Some(k.codec),
                    known: true,
                    reverified: true,
                };
            }
            log::warn!("original {hash} corrupt or unreadable: rewritten from the source");
            return Existing {
                present: true,
                codec: None,
                known: true,
                reverified: false,
            };
        }
        let codec = self.identify(hash);
        if codec.is_none() {
            log::warn!(
                "original {hash} on disk does not match its hash: rewritten from the source"
            );
        }
        Existing {
            present: true,
            codec,
            known: false,
            reverified: false,
        }
    }

    /// Codec a blob on disk is saved with, verified by decoding it: `None`
    /// if the file does not give back the bytes of its hash with any codec
    /// (or is not readable). The header alone is not enough: an original may
    /// start by chance with the bytes of a compressed format.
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

    /// Compresses (if worth it and bit-for-bit reversible) and writes.
    /// `replace`: in place of an existing file with wrong content.
    fn store_bytes(
        &self,
        data: &[u8],
        ext: &str,
        hash: String,
        dest: &Path,
        replace: bool,
    ) -> Result<StoredBlob> {
        let orig_size = data.len() as u64;
        let mut codec = Codec::Raw;
        let mut compressed = None;
        if is_jpeg(data, ext) {
            if let Some(c) = jxl_from_jpeg(data) {
                if (c.len() as f64) < (orig_size as f64) * (1.0 - MIN_SAVING) {
                    // Bit-exact check before accepting.
                    if jpeg_from_jxl(&c)
                        .map(|b| Self::hash_bytes(&b) == hash)
                        .unwrap_or(false)
                    {
                        codec = Codec::JxlJpeg;
                        compressed = Some(c);
                    }
                }
            }
        } else if zstd_worth_trying(ext) {
            let c = zstd::bulk::compress(data, ZSTD_LEVEL)?;
            if (c.len() as f64) < (orig_size as f64) * (1.0 - MIN_SAVING) {
                // Bit-exact check before accepting.
                let back = zstd::bulk::decompress(&c, data.len())?;
                if Self::hash_bytes(&back) == hash {
                    codec = Codec::Zstd;
                    compressed = Some(c);
                }
            }
        }

        let payload: &[u8] = compressed.as_deref().unwrap_or(data);
        if !self.write_atomic(dest, payload, replace)? {
            // Same content written meanwhile by someone else (maybe with
            // another codec): the one on disk wins.
            return self.already_written(hash, orig_size, dest);
        }
        Ok(StoredBlob {
            hash,
            codec,
            orig_size,
            stored_size: payload.len() as u64,
            new: true,
            repaired: false,
            reverified: false,
        })
    }

    /// Identity of a blob someone else wrote while we were writing it (same
    /// content, in the same import batch): codec and size of what is on
    /// disk, not of what we meant to write. Error if the file does not give
    /// back its hash with any codec.
    fn already_written(&self, hash: String, orig_size: u64, dest: &Path) -> Result<StoredBlob> {
        let codec = self
            .identify(&hash)
            .with_context(|| format!("blob {hash}: {}", tr!(ConcurrentCopyDamaged)))?;
        Ok(StoredBlob {
            stored_size: fs::metadata(dest)?.len(),
            hash,
            codec,
            orig_size,
            new: false,
            repaired: false,
            reverified: false,
        })
    }

    /// Copies a file to a temporary file in the originals folder, computing
    /// its hash, without loading it into memory.
    fn stream_to_temp(&self, src: &Path) -> Result<(tempfile::NamedTempFile, String, u64)> {
        let mut reader = BufReader::with_capacity(COPY_CHUNK, File::open(src)?);
        let tmp = tempfile::NamedTempFile::new_in(&self.root)?;
        let (total, hash) = {
            let mut out = std::io::BufWriter::with_capacity(COPY_CHUNK, tmp.as_file());
            let r = hash_copy(&mut reader, &mut out)?;
            out.flush()?;
            r
        };
        Ok((tmp, hash, total))
    }

    /// Moves a streamed original into place. False if meanwhile someone else
    /// wrote the same content (their file stays).
    fn persist_streamed(
        &self,
        tmp: tempfile::NamedTempFile,
        dest: &Path,
        replace: bool,
    ) -> Result<bool> {
        let dir = dest.parent().context("blob")?;
        fs::create_dir_all(dir)?;
        persist_synced(tmp, dir, dest, replace, Some("persist blob"))
    }

    /// Saves a large file (video) by streaming, without recompression; if
    /// the content is already there, `known` gives the codec it was saved
    /// with.
    pub fn put_file_streaming_known(
        &self,
        src: &Path,
        known: &dyn Fn(&str) -> Option<KnownBlob>,
    ) -> Result<StoredBlob> {
        let (tmp, hash, total) = self.stream_to_temp(src)?;
        let dest = self.path_for(&hash);
        let existing = self.existing(&hash, &dest, known);
        if let Some(codec) = existing.codec {
            // Already present: as it was saved (e.g. a TIFF compressed with zstd).
            let stored_size = fs::metadata(&dest)?.len();
            return Ok(StoredBlob {
                hash,
                codec,
                orig_size: total,
                stored_size,
                new: false,
                repaired: false,
                reverified: existing.reverified,
            });
        }
        if !self.persist_streamed(tmp, &dest, existing.present)? {
            return self.already_written(hash, total, &dest);
        }
        Ok(StoredBlob {
            hash,
            codec: Codec::Raw,
            orig_size: total,
            stored_size: total,
            new: true,
            repaired: existing.known,
            reverified: false,
        })
    }

    /// Rewrites an original from the source file (repair after a failed
    /// verification), replacing the one on disk. `None` if the source no
    /// longer has that content: then nothing is written.
    pub fn rewrite_from(
        &self,
        src: &Path,
        ext: &str,
        hash: &str,
        streaming: bool,
    ) -> Result<Option<StoredBlob>> {
        let dest = self.path_for(hash);
        if streaming {
            let (tmp, got, total) = self.stream_to_temp(src)?;
            if got != hash {
                return Ok(None);
            }
            self.persist_streamed(tmp, &dest, true)?;
            return Ok(Some(StoredBlob {
                hash: got,
                codec: Codec::Raw,
                orig_size: total,
                stored_size: total,
                new: true,
                repaired: true,
                reverified: false,
            }));
        }
        let data = fs::read(src)?;
        if Self::hash_bytes(&data) != hash {
            return Ok(None);
        }
        let mut b = self.store_bytes(&data, ext, hash.to_string(), &dest, true)?;
        b.repaired = true;
        Ok(Some(b))
    }

    /// Returns the original bytes, identical to the imported ones.
    pub fn read(&self, hash: &str, codec: Codec) -> Result<Vec<u8>> {
        let raw = fs::read(self.path_for(hash)).with_context(|| format!("blob {hash}"))?;
        match codec {
            Codec::Raw => Ok(raw),
            Codec::Zstd => Ok(zstd::stream::decode_all(&raw[..])?),
            Codec::JxlJpeg => jpeg_from_jxl(&raw),
        }
    }

    /// Writes the original bytes to `out` without loading them all into
    /// memory (except JPEG XL, which only concerns JPEG). Returns the hash of
    /// what was written, to compare with the expected one.
    pub fn copy_to(&self, hash: &str, codec: Codec, out: &mut dyn Write) -> Result<String> {
        let path = self.path_for(hash);
        let (_, got) = match codec {
            Codec::Raw => hash_copy(
                &mut BufReader::new(File::open(&path).with_context(|| format!("blob {hash}"))?),
                out,
            )?,
            Codec::Zstd => hash_copy(
                &mut zstd::stream::read::Decoder::new(
                    File::open(&path).with_context(|| format!("blob {hash}"))?,
                )?,
                out,
            )?,
            Codec::JxlJpeg => hash_copy(&mut &self.read(hash, codec)?[..], out)?,
        };
        Ok(got)
    }

    /// Checks that the decoded blob still matches its hash.
    pub fn verify(&self, hash: &str, codec: Codec) -> Result<bool> {
        Ok(self.copy_to(hash, codec, &mut std::io::sink())? == hash)
    }

    /// Writes `payload` to `dest` (atomically). False if meanwhile someone
    /// else wrote the same content, maybe with another codec: their file
    /// stays, and that one counts (see `already_written`).
    fn write_atomic(&self, dest: &Path, payload: &[u8], replace: bool) -> Result<bool> {
        let dir = dest.parent().context("blob")?;
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(payload)?;
        persist_synced(tmp, dir, dest, replace, None)
    }
}

impl BlobStore {
    /// Durability barrier for an import batch, to call before writing the
    /// batch to the catalog (the original must be safe before the row that
    /// records it). Every file of the batch and its folder already had their
    /// `fsync` (see `write_atomic`), which on macOS only brings the data as
    /// far as the disk cache: here a single F_FULLFSYNC (on the `hash` file
    /// and its folder) flushes that whole cache, so for all files of the
    /// batch, instead of one per file (tens of milliseconds each). Where
    /// F_FULLFSYNC is not supported it falls back to `fsync` (see
    /// [`full_sync`]), with the weaker guarantee described there. Elsewhere
    /// every file was already made durable by `sync_all` and this does
    /// nothing.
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

/// Brings a file's content down to the physical medium, also flushing the
/// disk cache. On macOS the standard library's `File::sync_all` already uses
/// F_FULLFSYNC, but it fails where the file system does not support it (SMB,
/// NAS, some external disks): there it falls back to a plain `fsync` instead
/// of failing the operation. In that case the guarantee is weaker: the data
/// reaches the disk (or the server) but may stay in its cache, and a
/// disconnect or power loss right after can lose it. Elsewhere it is
/// equivalent to `sync_all`.
pub fn full_sync(f: &fs::File) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: descriptor valid for the whole duration of the call.
        if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_FULLFSYNC) } != -1 {
            return Ok(());
        }
        sync_file(f)
    }
    #[cfg(not(target_os = "macos"))]
    f.sync_all()
}

/// Like [`full_sync`], starting from the path of an already closed file. On
/// Windows `FlushFileBuffers` requires a handle opened for writing (read-only
/// gives "Access denied", error 5): there the file is opened for writing.
pub fn full_sync_path(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let f = fs::File::open(path)?;
    #[cfg(not(unix))]
    let f = fs::File::options().write(true).open(path)?;
    full_sync(&f)
}

/// Brings a just-written file's content to disk. On macOS a plain `fsync`
/// (see [`BlobStore::durability_barrier`] for flushing the disk cache);
/// elsewhere `sync_all`.
pub fn sync_file(f: &fs::File) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: descriptor valid for the whole duration of the call.
        if unsafe { libc::fsync(f.as_raw_fd()) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    f.sync_all()
}

/// Makes the rename just done durable: without it, a power loss can make
/// the file disappear even if the catalog already records it. On macOS it
/// is a plain `fsync` of the folder (it reaches the disk cache): flushing
/// the cache is then done by an F_FULLFSYNC (see
/// [`BlobStore::durability_barrier`] and [`full_sync`]). An error is not
/// reported: the rename already happened. On Windows folders cannot be
/// opened this way: there it is not needed.
pub fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = sync_file(&d);
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Buffer size for streamed copies (originals, backup files).
const COPY_CHUNK: usize = 1 << 20;

/// Copies `src` into `out` through a 1 MiB buffer, returning the bytes
/// copied and the BLAKE3 (hex) of what went through.
pub fn hash_copy(src: &mut dyn Read, out: &mut dyn Write) -> Result<(u64, String)> {
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut n = 0u64;
    loop {
        let k = src.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        out.write_all(&buf[..k])?;
        n += k as u64;
    }
    Ok((n, h.finalize().to_hex().to_string()))
}

/// Syncs `tmp` and moves it to `dest` (in `dir`), then syncs the folder.
/// With `replace` (wrong content in the right place) an existing `dest` is
/// overwritten; otherwise false if meanwhile someone else wrote `dest`
/// (another thread with the same content): their file stays. `context`, if
/// any, is added to a failed move.
fn persist_synced(
    tmp: tempfile::NamedTempFile,
    dir: &Path,
    dest: &Path,
    replace: bool,
    context: Option<&'static str>,
) -> Result<bool> {
    let wrap = |e: anyhow::Error| match context {
        Some(c) => e.context(c),
        None => e,
    };
    sync_file(tmp.as_file())?;
    if replace {
        tmp.persist(dest).map_err(|e| wrap(e.into()))?;
    } else {
        match persist_new(tmp, dest) {
            Ok(()) => {}
            Err(_) if dest.exists() => return Ok(false),
            Err(e) => return Err(wrap(e.into())),
        }
    }
    sync_dir(dir);
    Ok(true)
}

/// Moves the temporary file to `dest` without overwriting an existing file.
/// The exclusive rename (`renamex_np`/`renameat2` with RENAME_EXCL) does not
/// exist on exFAT, FAT32, NTFS via macFUSE, SMB… (error 45 "Operation not
/// supported" on external disks): there existence is checked, then renamed.
/// The small window between check and rename is harmless for blobs (same
/// name = same content) and for export (names already chosen as free).
pub(crate) fn persist_new(tmp: tempfile::NamedTempFile, dest: &Path) -> std::io::Result<()> {
    match tmp.persist_noclobber(dest) {
        Ok(_) => Ok(()),
        Err(e) if exclusive_rename_unsupported(&e.error) && !dest.exists() => {
            e.file.persist(dest).map(|_| ()).map_err(|e| e.error)
        }
        Err(e) => Err(e.error),
    }
}

fn exclusive_rename_unsupported(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    // ENOTSUP (45 on macOS, 95 on Linux), EINVAL from some drivers, ENOSYS.
    // On Linux, where `renameat2` is missing, tempfile falls back to a link
    // (link + unlink): on FAT/exFAT and some FUSE file systems the link is
    // rejected with EPERM. A real permission denial still makes the normal
    // rename that follows fail too.
    let eperm_link = cfg!(target_os = "linux") && e.raw_os_error() == Some(1);
    matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::InvalidInput)
        || matches!(
            e.raw_os_error(),
            Some(45) | Some(95) | Some(22) | Some(38) | Some(78)
        )
        || eperm_link
}

/// Available bytes from the `statvfs` fields. Some file systems (network,
/// FUSE) leave `f_frsize` at 0: `f_bsize` is used. A volume that claims 0
/// blocks in total does not know how much space it has: `None`, never a fake
/// 0 that would block an import.
#[cfg_attr(not(unix), allow(dead_code))]
fn space_from_statvfs(blocks: u64, avail: u64, frsize: u64, bsize: u64) -> Option<u64> {
    let unit = if frsize > 0 { frsize } else { bsize };
    if blocks == 0 || unit == 0 {
        return None;
    }
    Some(avail.saturating_mul(unit))
}

/// Free space (bytes available to this user) on the volume of `path`;
/// `None` if it cannot be determined.
pub fn free_space(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|p| p.exists())?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(existing.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c` is a valid C string, `st` a struct to be filled.
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        let (blocks, avail, frsize, bsize) = (
            st.f_blocks as u64,
            st.f_bavail as u64,
            st.f_frsize as u64,
            st.f_bsize as u64,
        );
        space_from_statvfs(blocks, avail, frsize, bsize)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = existing
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut avail: u64 = 0;
        // SAFETY: zero-terminated string, pointers valid or null.
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut avail,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(avail)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = existing;
        None
    }
}

/// True if `path` is on the same volume as the home folder (the system
/// disk). False for external and network disks, which can disappear while
/// the app is working. When in doubt, true.
pub fn on_boot_volume(path: &Path) -> bool {
    // The first existing ancestor (the file may not exist yet).
    let existing = path.ancestors().find(|p| p.exists()).unwrap_or(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Some(home) = std::env::var_os("HOME") else {
            return true;
        };
        match (fs::metadata(existing), fs::metadata(home)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev(),
            _ => true,
        }
    }
    #[cfg(windows)]
    {
        let sys = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let abs = fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
        windows_on_system_drive(&abs.to_string_lossy(), &sys)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = existing;
        true
    }
}

/// Windows part of [`on_boot_volume`], on a path as text (so it can be
/// tested on every system): true if the path is on the system drive
/// (`system_drive`, e.g. "C:"), also in the extended form `\\?\C:\…`.
/// False for network paths (`\\server\…`, `\\?\UNC\…`) and for other
/// volumes (`\\?\Volume{…}\`). A path without a drive (relative) counts
/// as on the system drive.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_on_system_drive(path: &str, system_drive: &str) -> bool {
    let sys = system_drive.chars().next().map(|c| c.to_ascii_uppercase());
    let verbatim = path
        .strip_prefix(r"\\?\")
        .or_else(|| path.strip_prefix(r"\\.\"));
    let rest = verbatim.unwrap_or(path);
    let mut chars = rest.chars();
    match (chars.next(), chars.next()) {
        (Some(l), Some(':')) if l.is_ascii_alphabetic() => Some(l.to_ascii_uppercase()) == sys,
        // Network, volumes without a letter, other extended forms.
        _ if path.starts_with(r"\\") || path.starts_with("//") => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_copy_counts_and_hashes_across_chunks() {
        let data: Vec<u8> = (0..COPY_CHUNK * 2 + 17).map(|i| (i % 251) as u8).collect();
        let mut out = Vec::new();
        let (n, h) = hash_copy(&mut &data[..], &mut out).unwrap();
        assert_eq!(n, data.len() as u64);
        assert_eq!(out, data);
        assert_eq!(h, blake3::hash(&data).to_hex().to_string());
    }

    #[test]
    fn persist_synced_keeps_or_replaces_existing() {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("blob");
        let write_tmp = |b: &[u8]| {
            let mut t = tempfile::NamedTempFile::new_in(d.path()).unwrap();
            t.write_all(b).unwrap();
            t
        };
        assert!(persist_synced(write_tmp(b"one"), d.path(), &dest, false, None).unwrap());
        // Someone else's file stays: false, content untouched.
        assert!(!persist_synced(write_tmp(b"two"), d.path(), &dest, false, None).unwrap());
        assert_eq!(fs::read(&dest).unwrap(), b"one");
        // Replace overwrites.
        assert!(persist_synced(write_tmp(b"three"), d.path(), &dest, true, None).unwrap());
        assert_eq!(fs::read(&dest).unwrap(), b"three");
    }

    #[test]
    fn windows_system_drive_from_path_text() {
        for (p, on) in [
            (r"C:\Users\a\L.photoapp", true),
            (r"c:\x", true),
            (r"\\?\C:\Photos\L.photoapp", true),
            (r"D:\Photos", false),
            (r"\\?\E:\Photos", false),
            (r"\\nas\photos\L.photoapp", false),
            (r"\\?\UNC\nas\photos", false),
            (r"\\?\Volume{0a1b}\Photos", false),
            (r"relative\L.photoapp", true),
        ] {
            assert_eq!(windows_on_system_drive(p, "C:"), on, "{p}");
        }
        assert!(windows_on_system_drive(r"D:\Photos", "d:"));
    }

    /// Invalid signature and a stream rejected by libjxl are corrupt
    /// content; library errors are not.
    #[test]
    fn jxl_decode_errors_are_classified() {
        use jpegxl_rs::DecodeError;
        assert!(is_content_error(&jxl_decode_error(
            DecodeError::InvalidInput
        )));
        assert!(is_content_error(&jxl_decode_error(
            DecodeError::GenericError
        )));
        assert!(!is_content_error(&jxl_decode_error(
            DecodeError::CannotCreateDecoder
        )));
    }

    /// Same content written meanwhile by someone else with another codec:
    /// whoever comes later returns what is on disk, not new.
    #[test]
    fn losing_a_write_race_returns_what_is_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 7) as u8).collect();
        let hash = BlobStore::hash_bytes(&data);
        let dest = store.path_for(&hash);
        // The first saves it as it is (extension without compression).
        let first = store
            .store_bytes(&data, "bin", hash.clone(), &dest, false)
            .unwrap();
        assert_eq!(first.codec, Codec::Raw);
        assert!(first.new);
        // The second would compress with zstd, but the file already exists.
        let second = store
            .store_bytes(&data, "tiff", hash.clone(), &dest, false)
            .unwrap();
        assert_eq!(second.codec, Codec::Raw);
        assert!(!second.new);
        assert_eq!(second.stored_size, data.len() as u64);
        assert!(store.verify(&hash, second.codec).unwrap());
        // The same, streaming.
        let src = dir.path().join("source.tiff");
        std::fs::write(&src, &data).unwrap();
        let (tmp, h, total) = store.stream_to_temp(&src).unwrap();
        assert_eq!(h, hash);
        assert!(!store.persist_streamed(tmp, &dest, false).unwrap());
        let b = store.already_written(h, total, &dest).unwrap();
        assert_eq!((b.codec, b.new), (Codec::Raw, false));
    }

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
        // Test JPEG with realistic content (gradients + noise).
        let img = image::RgbImage::from_fn(640, 480, |x, y| {
            let n = ((x * 7919 + y * 104729) % 97) as u8;
            image::Rgb([(x / 3) as u8 ^ n, (y / 2) as u8, ((x + y) / 4) as u8])
        });
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&img)
            .unwrap();
        let a = store.put_bytes(&jpeg, "jpg").unwrap();
        assert_eq!(a.codec, Codec::JxlJpeg, "the JPEG should be recompressed");
        assert!(a.stored_size < a.orig_size);
        assert_eq!(store.read(&a.hash, a.codec).unwrap(), jpeg);
        // Codec detection on an already present blob.
        assert_eq!(store.put_bytes(&jpeg, "jpg").unwrap().codec, Codec::JxlJpeg);
    }

    #[test]
    fn unknown_existing_blob_is_verified_before_adoption() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 7) as u8).collect();
        let hash = BlobStore::hash_bytes(&data);
        // In the right place there is a file with wrong content (interrupted
        // write, bad sector): it must not be adopted.
        let path = store.path_for(&hash);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"garbage").unwrap();
        let b = store.put_bytes(&data, "tiff").unwrap();
        assert!(b.new, "rewritten, so to be verified and recorded as new");
        assert_eq!(b.codec, Codec::Zstd);
        assert_eq!(store.read(&hash, b.codec).unwrap(), data);

        // A correct blob unknown to the catalog is adopted with its codec.
        let again = store.put_bytes(&data, "tiff").unwrap();
        assert!(!again.new);
        assert_eq!(again.codec, Codec::Zstd);

        // An uncompressed original starting with the zstd signature stays Raw.
        let mut tricky = vec![0x28, 0xB5, 0x2F, 0xFD];
        tricky.extend((0..5000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8));
        let h = BlobStore::hash_bytes(&tricky);
        let p = store.path_for(&h);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &tricky).unwrap();
        assert_eq!(store.identify(&h), Some(Codec::Raw));
        let b = store.put_bytes(&tricky, "bin").unwrap();
        assert_eq!((b.new, b.codec), (false, Codec::Raw));

        // The same for streamed files.
        let src = dir.path().join("video.mov");
        std::fs::write(&src, &data).unwrap();
        std::fs::write(&path, b"still wrong").unwrap();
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
        std::fs::write(store.path_for(&b.hash), b"damaged").unwrap();
        for streaming in [false, true] {
            let r = store
                .rewrite_from(&src, "tif", &b.hash, streaming)
                .unwrap()
                .unwrap();
            assert!(store.verify(&b.hash, r.codec).unwrap());
        }
        // Source changed meanwhile: no write, no orphans.
        std::fs::write(&src, b"other").unwrap();
        let before = store.list().len();
        assert!(store
            .rewrite_from(&src, "tif", &b.hash, true)
            .unwrap()
            .is_none());
        assert!(store
            .rewrite_from(&src, "tif", &b.hash, false)
            .unwrap()
            .is_none());
        assert_eq!(store.list().len(), before);
    }

    #[test]
    fn full_sync_works_on_files_and_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x");
        std::fs::write(&f, b"1").unwrap();
        full_sync_path(&f).unwrap();
        // Folders can be opened and synced only on Unix.
        #[cfg(unix)]
        full_sync(&File::open(dir.path()).unwrap()).unwrap();
    }

    #[test]
    fn known_damaged_or_resized_blob_is_repaired_from_source() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..100_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let a = store.put_bytes(&data, "bin").unwrap();
        let k = KnownBlob {
            codec: a.codec,
            stored_size: a.stored_size,
            damaged: None,
        };
        // Corrupt with the same size, not marked: trusted (no re-read).
        let mut bad = data.clone();
        bad[10] ^= 0xFF;
        std::fs::write(store.path_for(&a.hash), &bad).unwrap();
        let b = store.put_bytes_known(&data, "bin", &|_| Some(k)).unwrap();
        assert!(!b.new && !b.repaired);
        // Marked corrupt by verification: checked again and repaired.
        let b = store
            .put_bytes_known(&data, "bin", &|_| {
                Some(KnownBlob {
                    damaged: Some(Damage::Corrupt),
                    ..k
                })
            })
            .unwrap();
        assert!(b.new && b.repaired && !b.reverified);
        assert!(store.verify(&a.hash, b.codec).unwrap());
        // Size differs from the catalog's: even without verification.
        std::fs::write(store.path_for(&a.hash), b"short").unwrap();
        let src = dir.path().join("v.mov");
        std::fs::write(&src, &data).unwrap();
        let b = store.put_file_streaming_known(&src, &|_| Some(k)).unwrap();
        assert!(b.new && b.repaired);
        assert!(store.verify(&a.hash, Codec::Raw).unwrap());
        // Marked but intact: no write, but the mark must be removed.
        let b = store
            .put_bytes_known(&data, "bin", &|_| {
                Some(KnownBlob {
                    damaged: Some(Damage::Unreadable),
                    ..k
                })
            })
            .unwrap();
        assert!(!b.new && !b.repaired && b.reverified);
        // Intact but with another size in the catalog: same, with the real one.
        let b = store
            .put_bytes_known(&data, "bin", &|_| {
                Some(KnownBlob {
                    stored_size: 1,
                    ..k
                })
            })
            .unwrap();
        assert!(!b.new && b.reverified);
        assert_eq!(
            b.stored_size,
            std::fs::metadata(store.path_for(&a.hash)).unwrap().len()
        );
    }

    #[test]
    fn invalid_hashes_never_become_paths_outside_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path().join("originals")).unwrap();
        for bad in [
            "",
            "a",
            "../../../etc/passwd",
            "/etc/passwd",
            &"A".repeat(64),
            &format!("{}/", "a".repeat(63)),
        ] {
            assert!(!is_valid_hash(bad), "{bad}");
            let p = store.path_for(bad);
            assert!(
                p.starts_with(dir.path().join("originals")),
                "{}",
                p.display()
            );
            assert!(!p.exists());
        }
        assert!(is_valid_hash(&"0a".repeat(32)));
    }

    #[test]
    fn statvfs_fields_never_give_a_bogus_zero() {
        assert_eq!(space_from_statvfs(100, 10, 4096, 512), Some(40960));
        // f_frsize at 0: f_bsize is used.
        assert_eq!(space_from_statvfs(100, 10, 0, 512), Some(5120));
        // No blocks at all: unknown, not 0.
        assert_eq!(space_from_statvfs(0, 0, 4096, 4096), None);
        assert_eq!(space_from_statvfs(100, 10, 0, 0), None);
        assert_eq!(space_from_statvfs(1, u64::MAX, u64::MAX, 0), Some(u64::MAX));
    }

    #[test]
    fn exclusive_rename_fallback_errors() {
        assert!(exclusive_rename_unsupported(
            &std::io::Error::from_raw_os_error(95)
        ));
        assert!(exclusive_rename_unsupported(
            &std::io::Error::from_raw_os_error(45)
        ));
        // EPERM from the fallback link: only on Linux.
        assert_eq!(
            exclusive_rename_unsupported(&std::io::Error::from_raw_os_error(1)),
            cfg!(target_os = "linux")
        );
        assert!(!exclusive_rename_unsupported(
            &std::io::Error::from_raw_os_error(2)
        ));
    }

    #[test]
    fn free_space_is_known_for_temp_dirs() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_space(&dir.path().join("not/yet")).is_some_and(|b| b > 0));
    }

    #[test]
    fn home_is_on_boot_volume() {
        if let Some(h) = std::env::var_os("HOME") {
            assert!(on_boot_volume(Path::new(&h)));
            assert!(on_boot_volume(&Path::new(&h).join("does-not-exist/yet")));
        }
    }

    #[test]
    fn incompressible_stays_raw() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..50_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let a = store.put_bytes(&data, "jpg").unwrap();
        assert_eq!(a.codec, Codec::Raw);
        assert_eq!(store.read(&a.hash, a.codec).unwrap(), data);
    }
}
