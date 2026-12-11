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

/// Hash valido di un originale: 64 cifre esadecimali minuscole (BLAKE3).
/// Gli hash letti dal catalogo vanno controllati prima di farne percorsi: un
/// catalogo manomesso o rovinato non deve poter indicare file fuori
/// dall'archivio (`../`, percorsi assoluti) né far andare in panico chi
/// prende i primi caratteri.
pub fn is_valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Che cosa ha trovato l'ultima verifica di un originale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// Il contenuto non corrisponde più al suo hash (bit rot, scrittura rotta).
    Corrupt,
    /// Il file non si è potuto leggere (errore del disco, file mancante,
    /// disco scollegato): non dice nulla sul contenuto.
    Unreadable,
}

impl Damage {
    /// Nome salvato nel catalogo.
    pub fn as_str(self) -> &'static str {
        match self {
            Damage::Corrupt => "corrupt",
            Damage::Unreadable => "unreadable",
        }
    }
    /// Valore salvato nel catalogo; `None` se sconosciuto (scritto da una
    /// versione più nuova o rovinato): mai preso per "rovinato".
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "corrupt" => Some(Damage::Corrupt),
            "unreadable" => Some(Damage::Unreadable),
            _ => None,
        }
    }

    /// Come [`parse`](Self::parse), ma un valore sconosciuto vale
    /// "illeggibile": da ricontrollare, senza dire nulla sul contenuto.
    pub fn parse_or_unreadable(s: &str) -> Self {
        Self::parse(s).unwrap_or_else(|| {
            log::warn!("tipo di danno sconosciuto nel catalogo: {s:?}");
            Damage::Unreadable
        })
    }
}

/// Quanto il catalogo sa di un blob già registrato.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownBlob {
    pub codec: Codec,
    /// Dimensione del file su disco registrata nel catalogo.
    pub stored_size: u64,
    /// L'ultima verifica l'ha trovato rovinato o illeggibile.
    pub damaged: Option<Damage>,
}

/// Stato di un blob già su disco (vedi `BlobStore::existing`).
struct Existing {
    present: bool,
    codec: Option<Codec>,
    /// Il catalogo conosce il blob: se va scritto è una riparazione.
    known: bool,
    /// Il catalogo lo segnava rovinato (o con un'altra dimensione), ma
    /// riletto adesso è integro: segno e dimensione vanno corretti.
    reverified: bool,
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
    /// Il catalogo conosceva già questo contenuto, ma il file su disco
    /// mancava o non corrispondeva più: è stato riscritto dalla sorgente.
    pub repaired: bool,
    /// Il catalogo lo segnava rovinato o con un'altra dimensione, ma la
    /// rilettura l'ha trovato integro: il segno va tolto e la dimensione
    /// su disco (`stored_size`) aggiornata nel catalogo.
    pub reverified: bool,
}

/// Formati su cui una compressione generica tende a rendere qualcosa
/// (dati non compressi o compressi male). Per JPEG/HEIC/video non conviene.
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

/// Riconosce il codec di un blob già scritto dai primi byte.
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
    // Creazione del decodificatore: un errore qui (memoria, libreria) non
    // dice nulla sul contenuto.
    let dec = jpegxl_rs::decoder_builder()
        .build()
        .map_err(|e| anyhow::anyhow!("jxl: {e}"))?;
    match dec.reconstruct(data) {
        Ok((_, jpegxl_rs::decode::Data::Jpeg(j))) => Ok(j),
        Ok(_) => Err(ContentError(tr!(JxlNoReconstruction).to_string()).into()),
        Err(e) => Err(jxl_decode_error(e)),
    }
}

/// Errore della decodifica JPEG XL. Firma non valida o flusso che libjxl
/// rifiuta (`GenericError`: jpegxl-rs vi riporta ogni errore di libjxl,
/// quindi anche un flusso rovinato o troncato): il contenuto è rovinato.
/// Gli altri errori (creazione del decodificatore, errori interni o d'uso
/// della libreria) non dicono nulla del contenuto.
fn jxl_decode_error(e: jpegxl_rs::DecodeError) -> anyhow::Error {
    use jpegxl_rs::DecodeError;
    match e {
        e @ (DecodeError::InvalidInput | DecodeError::GenericError) => {
            ContentError(format!("jxl: {e}")).into()
        }
        e => anyhow::anyhow!("jxl: {e}"),
    }
}

/// Errore di formato o di decodifica di un originale: i suoi byte non sono
/// un flusso valido (rovinato), a differenza di un errore del disco, della
/// memoria o della libreria di decodifica (vedi [`is_content_error`]).
#[derive(Debug)]
pub(crate) struct ContentError(pub(crate) String);

impl std::fmt::Display for ContentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ContentError {}

/// Messaggi di zstd (vedi `ZSTD_getErrorName`) che vengono dal contenuto
/// del flusso, non dalla memoria o dai parametri: il blob è rovinato.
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

/// L'errore nella lettura di un originale viene dal suo contenuto (formato
/// non valido, flusso compresso rovinato o troncato) e non dal disco, dalla
/// memoria o dalla libreria di decodifica. Nel dubbio falso: chi lo usa
/// tratta l'originale come illeggibile, mai come rovinato.
pub(crate) fn is_content_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.is::<ContentError>()
            || c.downcast_ref::<std::io::Error>().is_some_and(|io| {
                io.raw_os_error().is_none()
                    && match io.kind() {
                        // zstd: "incomplete frame", il flusso finisce prima del tempo.
                        std::io::ErrorKind::UnexpectedEof => true,
                        std::io::ErrorKind::Other => {
                            ZSTD_CONTENT_ERRORS.contains(&io.to_string().as_str())
                        }
                        _ => false,
                    }
            })
    })
}

/// Nome (mai creato) usato come percorso per gli hash non validi.
const INVALID_HASH_PATH: &str = ".hash-non-valido";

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
                is_valid_hash(&name).then(|| (name, e.into_path()))
            })
            .collect()
    }

    /// File temporanei rimasti da scritture interrotte (più vecchi di
    /// un'ora): nelle cartelle dei blob e, per le copie in streaming, nella
    /// cartella degli originali stessa.
    pub fn stale_temps(&self) -> Vec<PathBuf> {
        crate::library::stale_temps_in(&self.root, 2)
    }

    /// Percorso dell'originale con questo hash. Un hash non valido (vedi
    /// [`is_valid_hash`]) dà un percorso dentro l'archivio che non esiste
    /// mai: nessuna lettura o cancellazione può uscire dall'archivio. Chi
    /// cancella deve comunque controllare l'hash prima.
    pub fn path_for(&self, hash: &str) -> PathBuf {
        if !is_valid_hash(hash) {
            return self.root.join(INVALID_HASH_PATH);
        }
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

    /// Com'è salvato un blob già su disco: dal catalogo se lo conosce,
    /// altrimenti verificandolo. `present` vero e `codec` assente = file con
    /// un contenuto che non corrisponde al suo nome, da sostituire.
    ///
    /// Un blob noto al catalogo non si rilegge (sarebbe troppo lento a ogni
    /// import), tranne se l'ultima verifica l'ha segnato come rovinato o se
    /// la sua dimensione su disco non è quella registrata: allora si
    /// verifica e, se non torna, si riscrive dalla sorgente che si ha in mano.
    /// Se invece torna (es. era solo illeggibile perché il disco era
    /// scollegato durante la verifica) il blob è integro: `reverified`.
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
            log::warn!("originale {hash} rovinato o illeggibile: riscritto dalla sorgente");
            return Existing {
                present: true,
                codec: None,
                known: true,
                reverified: false,
            };
        }
        let codec = self.identify(hash);
        if codec.is_none() {
            log::warn!("originale {hash} su disco non corrispondente al suo hash: riscritto dalla sorgente");
        }
        Existing {
            present: true,
            codec,
            known: false,
            reverified: false,
        }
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
                    // Verifica bit-exact prima di accettare.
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
                // Verifica bit-exact prima di accettare.
                let back = zstd::bulk::decompress(&c, data.len())?;
                if Self::hash_bytes(&back) == hash {
                    codec = Codec::Zstd;
                    compressed = Some(c);
                }
            }
        }

        let payload: &[u8] = compressed.as_deref().unwrap_or(data);
        if !self.write_atomic(dest, payload, replace)? {
            // Stesso contenuto scritto nel frattempo da un altro (magari con
            // un altro codec): vale quello sul disco.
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

    /// Identità di un blob che un altro ha scritto mentre lo si scriveva
    /// (stesso contenuto, nello stesso blocco di import): codec e dimensione
    /// di ciò che è sul disco, non di quello che si voleva scrivere. Errore
    /// se il file non ridà il suo hash con nessun codec.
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

    /// Porta al suo posto un originale copiato in streaming. Falso se nel
    /// frattempo un altro ha scritto lo stesso contenuto (il suo file resta).
    fn persist_streamed(
        &self,
        tmp: tempfile::NamedTempFile,
        dest: &Path,
        replace: bool,
    ) -> Result<bool> {
        let dir = dest.parent().context("blob")?;
        fs::create_dir_all(dir)?;
        sync_file(tmp.as_file())?;
        if replace {
            // Contenuto sbagliato al posto giusto: si sostituisce.
            tmp.persist(dest).context("persist blob")?;
        } else {
            match persist_new(tmp, dest) {
                Ok(()) => {}
                // Un altro thread ha scritto lo stesso contenuto nel frattempo.
                Err(_) if dest.exists() => return Ok(false),
                Err(e) => return Err(e).context("persist blob"),
            }
        }
        sync_dir(dir);
        Ok(true)
    }

    /// Salva un file grande (video) in streaming, senza ricompressione; se
    /// il contenuto c'è già, `known` dà il codec con cui era stato salvato.
    pub fn put_file_streaming_known(
        &self,
        src: &Path,
        known: &dyn Fn(&str) -> Option<KnownBlob>,
    ) -> Result<StoredBlob> {
        let (tmp, hash, total) = self.stream_to_temp(src)?;
        let dest = self.path_for(&hash);
        let existing = self.existing(&hash, &dest, known);
        if let Some(codec) = existing.codec {
            // Già presente: com'era stato salvato (es. un TIFF compresso con zstd).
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

    /// Riscrive un originale dal file sorgente (riparazione dopo una verifica
    /// fallita), sostituendo quello su disco. `None` se la sorgente non ha
    /// più quel contenuto: in quel caso non si scrive nulla.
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
            Codec::Raw => pump(&mut BufReader::new(
                File::open(&path).with_context(|| format!("blob {hash}"))?,
            ))?,
            Codec::Zstd => pump(&mut zstd::stream::read::Decoder::new(
                File::open(&path).with_context(|| format!("blob {hash}"))?,
            )?)?,
            Codec::JxlJpeg => pump(&mut &self.read(hash, codec)?[..])?,
        }
        Ok(hasher.finalize().to_hex().to_string())
    }

    /// Controlla che il blob decodificato corrisponda ancora al suo hash.
    pub fn verify(&self, hash: &str, codec: Codec) -> Result<bool> {
        Ok(self.copy_to(hash, codec, &mut std::io::sink())? == hash)
    }

    /// Scrive `payload` in `dest` (in modo atomico). Falso se nel frattempo
    /// un altro ha scritto lo stesso contenuto, magari con un altro codec:
    /// il suo file resta, e conta quello (vedi `already_written`).
    fn write_atomic(&self, dest: &Path, payload: &[u8], replace: bool) -> Result<bool> {
        let dir = dest.parent().context("blob")?;
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(payload)?;
        sync_file(tmp.as_file())?;
        if replace {
            tmp.persist(dest)?;
            sync_dir(dir);
            return Ok(true);
        }
        match persist_new(tmp, dest) {
            Ok(()) => {
                sync_dir(dir);
                Ok(true)
            }
            Err(_) if dest.exists() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

impl BlobStore {
    /// Barriera di durabilità per un blocco di import, da chiamare prima di
    /// scrivere il blocco nel catalogo (l'originale deve essere al sicuro
    /// prima della riga che lo registra). Ogni file del blocco e la sua
    /// cartella hanno già avuto il loro `fsync` (vedi `write_atomic`), che su
    /// macOS porta i dati solo fino alla cache del disco: qui un solo
    /// F_FULLFSYNC (sul file `hash` e sulla sua cartella) svuota quella cache
    /// per intero, quindi per tutti i file del blocco, invece di uno per
    /// file (che costa decine di millisecondi ciascuno). Dove F_FULLFSYNC non
    /// è supportato si ripiega su `fsync` (vedi [`full_sync`]), con la
    /// garanzia più debole descritta lì. Altrove ogni file è già stato reso
    /// durevole da `sync_all` e questa non fa nulla.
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
/// far fallire l'operazione. In quel caso la garanzia è più debole: i dati
/// arrivano al disco (o al server) ma possono restare nella sua cache, e un
/// distacco o un'interruzione di corrente subito dopo può perderli. Altrove
/// equivale a `sync_all`.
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
/// Su macOS è un `fsync` semplice della cartella (arriva fino alla cache
/// del disco): lo svuotamento della cache lo fa poi un F_FULLFSYNC (vedi
/// [`BlobStore::durability_barrier`] e [`full_sync`]). Un errore non si
/// segnala: la rinomina è già avvenuta. Su Windows le cartelle non si
/// possono aprire così: lì non serve.
pub(crate) fn sync_dir(dir: &Path) {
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
        Err(e) if exclusive_rename_unsupported(&e.error) && !dest.exists() => {
            e.file.persist(dest).map(|_| ()).map_err(|e| e.error)
        }
        Err(e) => Err(e.error),
    }
}

fn exclusive_rename_unsupported(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    // ENOTSUP (45 su macOS, 95 su Linux), EINVAL da alcuni driver, ENOSYS.
    // Su Linux, dove `renameat2` manca, tempfile ripiega su un collegamento
    // (link + unlink): su FAT/exFAT e su alcuni file system FUSE il
    // collegamento è rifiutato con EPERM. Un vero permesso negato fa fallire
    // comunque anche la rinomina normale che segue.
    let eperm_link = cfg!(target_os = "linux") && e.raw_os_error() == Some(1);
    matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::InvalidInput)
        || matches!(
            e.raw_os_error(),
            Some(45) | Some(95) | Some(22) | Some(38) | Some(78)
        )
        || eperm_link
}

/// Byte disponibili dai campi di `statvfs`. Alcuni file system (di rete,
/// FUSE) lasciano `f_frsize` a 0: si usa `f_bsize`. Un volume che dice di
/// avere 0 blocchi in tutto non sa quanto spazio ha: `None`, mai uno 0 finto
/// che blocchi un import.
#[cfg_attr(not(unix), allow(dead_code))]
fn space_from_statvfs(blocks: u64, avail: u64, frsize: u64, bsize: u64) -> Option<u64> {
    let unit = if frsize > 0 { frsize } else { bsize };
    if blocks == 0 || unit == 0 {
        return None;
    }
    Some(avail.saturating_mul(unit))
}

/// Spazio libero (byte disponibili per questo utente) sul volume di `path`;
/// `None` se non si riesce a saperlo.
pub fn free_space(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|p| p.exists())?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(existing.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c` è una stringa C valida, `st` una struttura da riempire.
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
        // SAFETY: stringa terminata da zero, puntatori validi o nulli.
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

/// Vero se `path` sta sullo stesso volume della cartella personale (il disco
/// di sistema). Falso per dischi esterni e di rete, che possono sparire
/// mentre l'app lavora. Nel dubbio vero.
pub fn on_boot_volume(path: &Path) -> bool {
    // Il primo antenato esistente (il file può non esserci ancora).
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

/// Parte di Windows di [`on_boot_volume`], su un percorso come testo (così
/// si prova su ogni sistema): vero se il percorso è sull'unità di sistema
/// (`system_drive`, es. "C:"), anche nella forma estesa `\\?\C:\…`. Falso
/// per i percorsi di rete (`\\server\…`, `\\?\UNC\…`) e per gli altri
/// volumi (`\\?\Volume{…}\`). Un percorso senza unità (relativo) conta
/// come sull'unità di sistema.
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
        // Rete, volumi senza lettera, altre forme estese.
        _ if path.starts_with(r"\\") || path.starts_with("//") => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_system_drive_from_path_text() {
        for (p, on) in [
            (r"C:\Users\a\L.photoapp", true),
            (r"c:\x", true),
            (r"\\?\C:\Foto\L.photoapp", true),
            (r"D:\Foto", false),
            (r"\\?\E:\Foto", false),
            (r"\\nas\foto\L.photoapp", false),
            (r"\\?\UNC\nas\foto", false),
            (r"\\?\Volume{0a1b}\Foto", false),
            (r"relativo\L.photoapp", true),
        ] {
            assert_eq!(windows_on_system_drive(p, "C:"), on, "{p}");
        }
        assert!(windows_on_system_drive(r"D:\Foto", "d:"));
    }

    /// Firma non valida e flusso rifiutato da libjxl sono un contenuto
    /// rovinato; gli errori della libreria no.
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

    /// Stesso contenuto scritto nel frattempo da un altro con un altro
    /// codec: chi arriva dopo restituisce ciò che è sul disco, non nuovo.
    #[test]
    fn losing_a_write_race_returns_what_is_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 7) as u8).collect();
        let hash = BlobStore::hash_bytes(&data);
        let dest = store.path_for(&hash);
        // Il primo lo salva così com'è (estensione senza compressione).
        let first = store
            .store_bytes(&data, "bin", hash.clone(), &dest, false)
            .unwrap();
        assert_eq!(first.codec, Codec::Raw);
        assert!(first.new);
        // Il secondo comprimerebbe con zstd, ma il file c'è già.
        let second = store
            .store_bytes(&data, "tiff", hash.clone(), &dest, false)
            .unwrap();
        assert_eq!(second.codec, Codec::Raw);
        assert!(!second.new);
        assert_eq!(second.stored_size, data.len() as u64);
        assert!(store.verify(&hash, second.codec).unwrap());
        // Lo stesso in streaming.
        let src = dir.path().join("sorgente.tiff");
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
        // JPEG di prova con contenuto realistico (gradienti + rumore).
        let img = image::RgbImage::from_fn(640, 480, |x, y| {
            let n = ((x * 7919 + y * 104729) % 97) as u8;
            image::Rgb([(x / 3) as u8 ^ n, (y / 2) as u8, ((x + y) / 4) as u8])
        });
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&img)
            .unwrap();
        let a = store.put_bytes(&jpeg, "jpg").unwrap();
        assert_eq!(
            a.codec,
            Codec::JxlJpeg,
            "il JPEG dovrebbe essere ricompresso"
        );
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
        assert!(
            b.new,
            "riscritto, quindi da verificare e registrare come nuovo"
        );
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
            let r = store
                .rewrite_from(&src, "tif", &b.hash, streaming)
                .unwrap()
                .unwrap();
            assert!(store.verify(&b.hash, r.codec).unwrap());
        }
        // Sorgente cambiata nel frattempo: niente scrittura, niente orfani.
        std::fs::write(&src, b"altro").unwrap();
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
        // Le cartelle si possono aprire e sincronizzare solo su Unix.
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
        // Rovinato con la stessa dimensione, non segnato: ci si fida (nessuna rilettura).
        let mut bad = data.clone();
        bad[10] ^= 0xFF;
        std::fs::write(store.path_for(&a.hash), &bad).unwrap();
        let b = store.put_bytes_known(&data, "bin", &|_| Some(k)).unwrap();
        assert!(!b.new && !b.repaired);
        // Segnato come rovinato dalla verifica: si ricontrolla e si ripara.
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
        // Dimensione diversa da quella del catalogo: anche senza verifica.
        std::fs::write(store.path_for(&a.hash), b"corto").unwrap();
        let src = dir.path().join("v.mov");
        std::fs::write(&src, &data).unwrap();
        let b = store.put_file_streaming_known(&src, &|_| Some(k)).unwrap();
        assert!(b.new && b.repaired);
        assert!(store.verify(&a.hash, Codec::Raw).unwrap());
        // Segnato ma integro: nessuna scrittura, ma il segno va tolto.
        let b = store
            .put_bytes_known(&data, "bin", &|_| {
                Some(KnownBlob {
                    damaged: Some(Damage::Unreadable),
                    ..k
                })
            })
            .unwrap();
        assert!(!b.new && !b.repaired && b.reverified);
        // Integro ma con un'altra dimensione nel catalogo: idem, con quella vera.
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
        // f_frsize a 0: si usa f_bsize.
        assert_eq!(space_from_statvfs(100, 10, 0, 512), Some(5120));
        // Nessun blocco in tutto: sconosciuto, non 0.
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
        // EPERM dal collegamento di ripiego: solo su Linux.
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
        assert!(free_space(&dir.path().join("non/ancora")).is_some_and(|b| b > 0));
    }

    #[test]
    fn home_is_on_boot_volume() {
        if let Some(h) = std::env::var_os("HOME") {
            assert!(on_boot_volume(Path::new(&h)));
            assert!(on_boot_volume(&Path::new(&h).join("non-esiste/ancora")));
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
