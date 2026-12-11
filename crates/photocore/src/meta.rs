//! Estrazione metadati (data, GPS, fotocamera, dimensioni) da foto, RAW e video.

use chrono::{NaiveDateTime, TimeZone};
use nom_exif::{Exif, ExifIter, ExifTag, MediaParser, MediaSource, TrackInfo, TrackInfoTag};
use std::path::Path;

pub const IMAGE_EXT: &[&str] = &[
    "jpg", "jpeg", "png", "tif", "tiff", "webp", "gif", "heic", "heif", "avif", "bmp",
];
pub const RAW_EXT: &[&str] = &[
    "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "raf", "orf", "rw2", "pef", "dng",
    "srw", "3fr", "iiq", "erf", "kdc", "dcr", "mrw", "raw", "rwl", "x3f",
];
pub const VIDEO_EXT: &[&str] = &[
    "mov", "mp4", "m4v", "avi", "mkv", "3gp", "mts", "m2ts", "webm",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Image,
    Raw,
    Video,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Image => "image",
            Kind::Raw => "raw",
            Kind::Video => "video",
        }
    }

    /// Dal nome salvato nel catalogo (l'inverso di [`as_str`](Self::as_str));
    /// qualunque valore sconosciuto è una foto.
    pub fn parse(s: &str) -> Kind {
        match s {
            "raw" => Kind::Raw,
            "video" => Kind::Video,
            _ => Kind::Image,
        }
    }
}

pub fn normalized_ext(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

pub fn classify(path: &Path) -> Option<Kind> {
    let ext = normalized_ext(path)?;
    let e = ext.as_str();
    if IMAGE_EXT.contains(&e) {
        Some(Kind::Image)
    } else if RAW_EXT.contains(&e) {
        Some(Kind::Raw)
    } else if VIDEO_EXT.contains(&e) {
        Some(Kind::Video)
    } else {
        None
    }
}

#[derive(Debug, Clone, Default)]
pub struct Meta {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub orientation: Option<u16>,
    /// Ora locale "naive" in secondi.
    pub taken_at: Option<i64>,
    pub tz_offset: Option<i32>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    pub duration_ms: Option<u64>,
    pub iso: Option<u32>,
    /// Tempo di esposizione in secondi.
    pub exposure: Option<f64>,
    pub fnumber: Option<f64>,
    /// Lunghezza focale in mm.
    pub focal: Option<f64>,
    /// EXIF UserComment (iOS vi scrive "Screenshot").
    pub user_comment: Option<String>,
}

fn clean(s: Option<&str>) -> Option<String> {
    s.map(|v| v.trim_matches(char::from(0)).trim().to_string())
        .filter(|v| !v.is_empty())
}

fn naive_secs(n: NaiveDateTime) -> i64 {
    chrono::Utc.from_utc_datetime(&n).timestamp()
}

/// Analizza "+27.1281+100.2508+000.000/" (ISO 6709).
pub fn parse_iso6709(s: &str) -> Option<(f64, f64)> {
    let s = s.trim_end_matches('/');
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, c) in s.char_indices().skip(1) {
        if c == '+' || c == '-' {
            parts.push(&s[start..i]);
            start = i;
        }
    }
    parts.push(&s[start..]);
    let lat: f64 = parts.first()?.parse().ok()?;
    let lon: f64 = parts.get(1)?.parse().ok()?;
    valid_coords(lat, lon)
}

fn valid_coords(lat: f64, lon: f64) -> Option<(f64, f64)> {
    if lat.is_finite()
        && lon.is_finite()
        && lat.abs() <= 90.0
        && lon.abs() <= 180.0
        && !(lat == 0.0 && lon == 0.0)
    {
        Some((lat, lon))
    } else {
        None
    }
}

fn from_exif(exif: &Exif, m: &mut Meta) {
    let s = |t| clean(exif.get(t).and_then(|v| v.as_str()));
    m.make = s(ExifTag::Make);
    m.model = s(ExifTag::Model);
    m.lens = s(ExifTag::LensModel);
    m.orientation = exif.get(ExifTag::Orientation).and_then(|v| v.as_u16());
    let rational = |t| {
        exif.get(t)
            .and_then(|v| {
                v.as_urational()
                    .map(|r| r.as_float())
                    .or_else(|| v.as_irational().map(|r| r.as_float()))
            })
            .filter(|f: &f64| f.is_finite() && *f > 0.0)
    };
    m.exposure = rational(ExifTag::ExposureTime);
    m.fnumber = rational(ExifTag::FNumber);
    m.focal = rational(ExifTag::FocalLength);
    m.iso = exif
        .get(ExifTag::ISOSpeedRatings)
        .and_then(|v| v.as_u16().map(u32::from).or_else(|| v.as_u32()))
        .filter(|&i| i > 0);
    m.user_comment = exif
        .get(ExifTag::UserComment)
        .and_then(|v| {
            v.as_str().map(str::to_string).or_else(|| {
                // Spesso è binario: 8 byte di codifica, poi il testo.
                v.as_u8array()
                    .map(|b| String::from_utf8_lossy(b.get(8..).unwrap_or(b)).into_owned())
            })
        })
        .and_then(|c| clean(Some(&c)));
    for tag in [
        ExifTag::DateTimeOriginal,
        ExifTag::CreateDate,
        ExifTag::ModifyDate,
    ] {
        if let Some((naive, off)) = exif.get(tag).and_then(|v| v.as_time_components()) {
            m.taken_at = Some(naive_secs(naive));
            m.tz_offset = off.map(|o| o.local_minus_utc());
            break;
        }
    }
    let dim = |t| {
        exif.get(t)
            .and_then(|v| v.as_u32().or_else(|| v.as_u16().map(u32::from)))
    };
    m.width = dim(ExifTag::ExifImageWidth).or_else(|| dim(ExifTag::ImageWidth));
    m.height = dim(ExifTag::ExifImageHeight).or_else(|| dim(ExifTag::ImageHeight));
    if let Ok(Some(gps)) = exif.get_gps_info() {
        let deg =
            |l: &nom_exif::LatLng| l.0.as_float() + l.1.as_float() / 60.0 + l.2.as_float() / 3600.0;
        let mut lat = deg(&gps.latitude);
        let mut lon = deg(&gps.longitude);
        if gps.latitude_ref == 'S' {
            lat = -lat;
        }
        if gps.longitude_ref == 'W' {
            lon = -lon;
        }
        if let Some((a, b)) = valid_coords(lat, lon) {
            m.lat = Some(a);
            m.lon = Some(b);
        }
    }
}

fn from_track(info: &TrackInfo, m: &mut Meta) {
    let s = |t| clean(info.get(t).and_then(|v| v.as_str()));
    m.make = s(TrackInfoTag::Make);
    m.model = s(TrackInfoTag::Model);
    if let Some((naive, off)) = info
        .get(TrackInfoTag::CreateDate)
        .and_then(|v| v.as_time_components())
    {
        // `naive` è già l'ora locale dello scatto quando l'offset è noto.
        m.taken_at = Some(naive_secs(naive));
        m.tz_offset = off.map(|o| o.local_minus_utc());
    }
    m.duration_ms = info.get(TrackInfoTag::DurationMs).and_then(|v| v.as_u64());
    m.width = info.get(TrackInfoTag::ImageWidth).and_then(|v| v.as_u32());
    m.height = info.get(TrackInfoTag::ImageHeight).and_then(|v| v.as_u32());
    if let Some((lat, lon)) = info
        .get(TrackInfoTag::GpsIso6709)
        .and_then(|v| v.as_str())
        .and_then(parse_iso6709)
    {
        m.lat = Some(lat);
        m.lon = Some(lon);
    }
}

/// Fallback per i RAW che nom-exif non legge (es. NEF/ARW particolari).
fn from_rawler(path: &Path, m: &mut Meta) {
    let Ok(src) = rawler::rawsource::RawSource::new(path) else {
        return;
    };
    let Ok(dec) = rawler::get_decoder(&src) else {
        return;
    };
    let Ok(md) = dec.raw_metadata(&src, &rawler::decoders::RawDecodeParams::default()) else {
        return;
    };
    m.make = m.make.take().or_else(|| clean(Some(&md.make)));
    m.model = m.model.take().or_else(|| clean(Some(&md.model)));
    if m.lens.is_none() {
        m.lens = clean(md.exif.lens_model.as_deref());
    }
    if m.taken_at.is_none() {
        if let Some(dt) = md.exif.date_time_original.as_deref() {
            if let Ok(n) = NaiveDateTime::parse_from_str(dt.trim(), "%Y:%m:%d %H:%M:%S") {
                m.taken_at = Some(naive_secs(n));
            }
        }
    }
    if m.lat.is_none() {
        if let Some(gps) = &md.exif.gps {
            if let (Some(la), Some(lo)) = (&gps.gps_latitude, &gps.gps_longitude) {
                let deg = |v: &[rawler::formats::tiff::Rational; 3]| {
                    v.iter()
                        .zip([1.0, 60.0, 3600.0])
                        .map(|(r, d)| {
                            if r.d == 0 {
                                0.0
                            } else {
                                r.n as f64 / r.d as f64 / d
                            }
                        })
                        .sum::<f64>()
                };
                let mut lat = deg(la);
                let mut lon = deg(lo);
                if gps.gps_latitude_ref.as_deref() == Some("S") {
                    lat = -lat;
                }
                if gps.gps_longitude_ref.as_deref() == Some("W") {
                    lon = -lon;
                }
                if let Some((a, b)) = valid_coords(lat, lon) {
                    m.lat = Some(a);
                    m.lon = Some(b);
                }
            }
        }
    }
}

/// Legge i metadati del file. Non fallisce mai: in caso di errore restituisce
/// quello che è riuscito a leggere.
pub fn read(path: &Path, kind: Kind) -> Meta {
    let mut m = Meta::default();
    let mut parser = MediaParser::new();
    if let Ok(ms) = MediaSource::file_path(path) {
        if ms.has_exif() {
            if let Ok(iter) = parser.parse::<_, _, ExifIter>(ms) {
                let exif: Exif = iter.into();
                from_exif(&exif, &mut m);
            }
        } else if ms.has_track() {
            if let Ok(info) = parser.parse::<_, _, TrackInfo>(ms) {
                from_track(&info, &mut m);
            }
        }
    }
    if kind == Kind::Raw && (m.taken_at.is_none() || m.make.is_none()) {
        from_rawler(path, &mut m);
    }
    if kind == Kind::Image {
        // Dimensioni reali dall'header (più affidabili dell'EXIF), dove supportato.
        if let Ok((w, h)) = image::image_dimensions(path) {
            m.width = Some(w);
            m.height = Some(h);
        }
    }
    // Con orientamento 5-8 l'immagine è ruotata di 90°: scambia le dimensioni mostrate.
    if matches!(m.orientation, Some(5..=8)) {
        std::mem::swap(&mut m.width, &mut m.height);
    }
    m
}

/// Dimensione massima del box `moov` letto per cercare l'identificativo
/// (di solito poche decine di KB anche per video lunghi).
const CONTENT_ID_MAX_MOOV: u64 = 64 << 20;

/// Legge solo il box `moov` (intestazione compresa) di un file ISO/QuickTime,
/// saltando gli altri box di primo livello con `seek`: i dati del video
/// (`mdat`) non si leggono mai. `None` se manca o è troppo grande.
fn read_moov(path: &Path) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut pos = 0u64;
    // Al massimo qualche decina di box di primo livello.
    for _ in 0..64 {
        if pos + 8 > len {
            return None;
        }
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 16];
        f.read_exact(&mut hdr[..8]).ok()?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let size = match size32 {
            1 => {
                f.read_exact(&mut hdr[8..16]).ok()?;
                u64::from_be_bytes(hdr[8..16].try_into().ok()?)
            }
            0 => len - pos,
            s => s,
        };
        // Con la dimensione a 64 bit l'intestazione è di 16 byte: un box più
        // corto è malformato. Somma controllata: la dimensione viene dal file.
        let min = if size32 == 1 { 16 } else { 8 };
        if size < min || pos.checked_add(size)? > len {
            return None;
        }
        if &typ == b"moov" {
            if size > CONTENT_ID_MAX_MOOV {
                return None;
            }
            f.seek(SeekFrom::Start(pos)).ok()?;
            let mut buf = vec![0u8; size as usize];
            f.read_exact(&mut buf).ok()?;
            return Some(buf);
        }
        pos += size;
    }
    None
}

/// Identificativo che l'iPhone scrive sia nella foto sia nel video di una
/// Live Photo (lo stesso valore nei due file): nella foto è il tag 0x11
/// della MakerNote Apple, nel video la chiave QuickTime
/// `com.apple.quicktime.content.identifier`. `None` se manca.
pub fn content_identifier(path: &Path, kind: Kind) -> Option<String> {
    use std::io::Read;
    match kind {
        Kind::Video => quicktime_content_id(&read_moov(path)?),
        _ => {
            // La MakerNote sta nell'EXIF, all'inizio del file.
            let mut head = Vec::new();
            std::fs::File::open(path)
                .ok()?
                .take(1 << 20)
                .read_to_end(&mut head)
                .ok()?;
            apple_makernote_content_id(&head)
        }
    }
}

/// Testo di un valore letto da un file: senza zeri finali e spazi.
fn id_text(raw: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(raw)
        .trim_end_matches('\0')
        .trim()
        .to_string();
    (!s.is_empty()).then_some(s)
}

/// Tag 0x11 (ContentIdentifier) della MakerNote Apple ("Apple iOS\0",
/// versione, ordine dei byte, poi una IFD con offset dall'inizio della MakerNote).
fn apple_makernote_content_id(b: &[u8]) -> Option<String> {
    const SIG: &[u8] = b"Apple iOS\0";
    let start = b.windows(SIG.len()).position(|w| w == SIG)?;
    let mn = &b[start..];
    let big = mn.get(12..14)? == b"MM";
    let u16_at = |o: usize| -> Option<u16> {
        let x: [u8; 2] = mn.get(o..o + 2)?.try_into().ok()?;
        Some(if big {
            u16::from_be_bytes(x)
        } else {
            u16::from_le_bytes(x)
        })
    };
    let u32_at = |o: usize| -> Option<usize> {
        let x: [u8; 4] = mn.get(o..o + 4)?.try_into().ok()?;
        Some(if big {
            u32::from_be_bytes(x)
        } else {
            u32::from_le_bytes(x)
        } as usize)
    };
    let n = u16_at(14)? as usize;
    for i in 0..n.min(512) {
        let e = 16 + i * 12;
        if u16_at(e)? != 0x0011 {
            continue;
        }
        let (typ, count) = (u16_at(e + 2)?, u32_at(e + 4)?);
        if typ != 2 || count == 0 || count > 256 {
            return None;
        }
        let raw = if count <= 4 {
            mn.get(e + 8..e + 8 + count)?
        } else {
            mn.get(u32_at(e + 8)?..)?.get(..count)?
        };
        return id_text(raw);
    }
    None
}

/// Box ISO/QuickTime figli di `b`: (tipo, contenuto).
fn qt_children(b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 8 <= b.len() {
        let size32 = u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as u64;
        let typ = [b[i + 4], b[i + 5], b[i + 6], b[i + 7]];
        let (hdr, size) = match size32 {
            1 => match b
                .get(i + 8..i + 16)
                .and_then(|x| <[u8; 8]>::try_from(x).ok())
            {
                Some(x) => (16u64, u64::from_be_bytes(x)),
                None => break,
            },
            0 => (8, (b.len() - i) as u64),
            s => (8, s),
        };
        // Confronto che non può andare in overflow: la dimensione viene da un
        // file non fidato e può valere fino a 2^64-1.
        if size < hdr || size > (b.len() - i) as u64 {
            break;
        }
        out.push((typ, &b[i + hdr as usize..i + size as usize]));
        i += size as usize;
    }
    out
}

/// Chiave `com.apple.quicktime.content.identifier` nei metadati QuickTime
/// (`moov/meta` con `keys` e `ilst`).
fn quicktime_content_id(b: &[u8]) -> Option<String> {
    const KEY: &[u8] = b"com.apple.quicktime.content.identifier";
    fn from_meta(b: &[u8]) -> Option<String> {
        let kids = qt_children(b);
        let keys = kids.iter().find(|(t, _)| t == b"keys")?.1;
        let ilst = kids.iter().find(|(t, _)| t == b"ilst")?.1;
        let n = u32::from_be_bytes(keys.get(4..8)?.try_into().ok()?);
        let mut o = 8usize;
        let mut index = None;
        for k in 1..=n.min(1024) {
            let size = u32::from_be_bytes(keys.get(o..o + 4)?.try_into().ok()?) as usize;
            if size < 8 {
                return None;
            }
            if keys.get(o + 8..o + size)? == KEY {
                index = Some(k);
                break;
            }
            o += size;
        }
        let index = index?;
        let item = qt_children(ilst)
            .into_iter()
            .find(|(t, _)| u32::from_be_bytes(*t) == index)?
            .1;
        let data = qt_children(item).into_iter().find(|(t, _)| t == b"data")?.1;
        // Indicatore del tipo (4 byte) e lingua (4 byte), poi il valore.
        id_text(data.get(8..)?)
    }
    fn search(b: &[u8], depth: usize) -> Option<String> {
        if depth > 6 {
            return None;
        }
        for (typ, body) in qt_children(b) {
            match &typ {
                b"moov" | b"trak" | b"udta" => {
                    if let Some(v) = search(body, depth + 1) {
                        return Some(v);
                    }
                }
                b"meta" => {
                    // QuickTime: contenitore semplice (inizia con un box
                    // `hdlr`); ISO: 4 byte di versione e flag prima dei figli.
                    let inner = if body.get(4..8) == Some(b"hdlr") {
                        body
                    } else {
                        // Box `meta` troppo corto: si passa ai box successivi.
                        match body.get(4..) {
                            Some(x) => x,
                            None => continue,
                        }
                    };
                    if let Some(v) = from_meta(inner) {
                        return Some(v);
                    }
                }
                _ => {}
            }
        }
        None
    }
    search(b, 0)
}

/// Per i test: MakerNote Apple con il solo identificativo, e metadati
/// QuickTime (`meta` con `hdlr`, `keys`, `ilst`) con la stessa chiave.
#[doc(hidden)]
pub mod testdata {
    pub fn apple_makernote(id: &str) -> Vec<u8> {
        let mut v = b"Apple iOS\0\0\x01MM".to_vec();
        v.extend_from_slice(&1u16.to_be_bytes());
        let val = format!("{id}\0");
        v.extend_from_slice(&0x0011u16.to_be_bytes());
        v.extend_from_slice(&2u16.to_be_bytes());
        v.extend_from_slice(&(val.len() as u32).to_be_bytes());
        v.extend_from_slice(&(16u32 + 12 + 4).to_be_bytes());
        v.extend_from_slice(&0u32.to_be_bytes()); // IFD successiva
        v.extend_from_slice(val.as_bytes());
        v
    }

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    /// Box `meta` da mettere dentro `moov`.
    pub fn quicktime_meta(id: &str) -> Vec<u8> {
        const KEY: &[u8] = b"com.apple.quicktime.content.identifier";
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(b"mdta");
        hdlr.extend_from_slice(&[0u8; 13]);
        let mut keys = vec![0u8; 4];
        keys.extend_from_slice(&1u32.to_be_bytes());
        keys.extend_from_slice(&((KEY.len() + 8) as u32).to_be_bytes());
        keys.extend_from_slice(b"mdta");
        keys.extend_from_slice(KEY);
        let mut data = 1u32.to_be_bytes().to_vec();
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(id.as_bytes());
        let item = boxed(&1u32.to_be_bytes(), &boxed(b"data", &data));
        let mut body = boxed(b"hdlr", &hdlr);
        body.extend(boxed(b"keys", &keys));
        body.extend(boxed(b"ilst", &item));
        boxed(b"meta", &body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_identifiers_from_makernote_and_quicktime() {
        let id = "8E8D3B5C-2F3A-4C3B-9D5E-0A1B2C3D4E5F";
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1, 0, 0];
        jpeg.extend(b"Exif\0\0junk");
        jpeg.extend(testdata::apple_makernote(id));
        assert_eq!(apple_makernote_content_id(&jpeg).as_deref(), Some(id));
        assert_eq!(apple_makernote_content_id(b"niente"), None);
        let mut moov = 8u32.to_be_bytes().to_vec();
        moov.extend(b"mvhd");
        moov.extend(testdata::quicktime_meta(id));
        let mut mov = 16u32.to_be_bytes().to_vec();
        mov.extend(b"ftypqt  \0\0\0\0");
        mov.extend(((moov.len() + 8) as u32).to_be_bytes());
        mov.extend(b"moov");
        mov.extend(moov);
        assert_eq!(quicktime_content_id(&mov).as_deref(), Some(id));
        assert_eq!(quicktime_content_id(&mov[..20]), None);
        // Dal file: solo il box `moov`, anche dopo un `mdat` grande (con
        // dimensione a 64 bit) che non viene letto.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.mov");
        let mut file = mov[..16].to_vec();
        let mdat_len = 16u64 + 3_000_000;
        file.extend(1u32.to_be_bytes());
        file.extend(b"mdat");
        file.extend(mdat_len.to_be_bytes());
        file.resize(16 + mdat_len as usize, 0);
        file.extend(&mov[16..]);
        std::fs::write(&path, &file).unwrap();
        assert_eq!(content_identifier(&path, Kind::Video).as_deref(), Some(id));
        assert_eq!(read_moov(&path).unwrap(), &mov[16..]);
        std::fs::write(&path, &mov[..16]).unwrap();
        assert_eq!(content_identifier(&path, Kind::Video), None);
    }

    /// Box con dimensioni ostili (a 64 bit enormi, più corte dell'intestazione,
    /// zero, oltre la fine): nessun panico, nessun risultato inventato.
    #[test]
    fn hostile_box_sizes_never_panic() {
        let mut hostile: Vec<Vec<u8>> = Vec::new();
        for big in [
            u64::MAX,
            u64::MAX - 7,
            u64::MAX - 15,
            1 << 63,
            15,
            0,
            16,
            17,
        ] {
            let mut v = 1u32.to_be_bytes().to_vec();
            v.extend(b"moov");
            v.extend(big.to_be_bytes());
            v.extend([0u8; 8]);
            hostile.push(v);
        }
        for s32 in [2u32, 7, u32::MAX, 9, 0] {
            let mut v = s32.to_be_bytes().to_vec();
            v.extend(b"meta");
            v.extend([0u8; 4]);
            hostile.push(v);
        }
        // `meta` di 8 byte (senza versione e flag) seguito da un `meta` valido.
        let id = "ID-1";
        let mut short_then_good = 8u32.to_be_bytes().to_vec();
        short_then_good.extend(b"meta");
        short_then_good.extend(testdata::quicktime_meta(id));
        for b in &hostile {
            let _ = qt_children(b);
            assert_eq!(quicktime_content_id(b), None);
            for cut in 0..b.len() {
                let _ = quicktime_content_id(&b[..cut]);
            }
        }
        assert_eq!(quicktime_content_id(&short_then_good).as_deref(), Some(id));
        // Dal file: 64 bit con dimensione minore di 16 o enorme.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.mov");
        for big in [u64::MAX, 8, 15, 0] {
            let mut v = 1u32.to_be_bytes().to_vec();
            v.extend(b"moov");
            v.extend(big.to_be_bytes());
            v.extend([0u8; 32]);
            std::fs::write(&path, &v).unwrap();
            assert_eq!(read_moov(&path), None, "dimensione {big}");
        }
        // Dimensione a 32 bit minore dell'intestazione.
        let mut v = 4u32.to_be_bytes().to_vec();
        v.extend(b"moov");
        v.extend([0u8; 32]);
        std::fs::write(&path, &v).unwrap();
        assert_eq!(read_moov(&path), None);
    }

    #[test]
    fn iso6709() {
        assert_eq!(
            parse_iso6709("+27.1281+100.2508+000.000/"),
            Some((27.1281, 100.2508))
        );
        assert_eq!(
            parse_iso6709("-33.8688+151.2093/"),
            Some((-33.8688, 151.2093))
        );
        assert_eq!(parse_iso6709("+45.4642-009.1900/"), Some((45.4642, -9.19)));
    }

    #[test]
    fn classify_ext() {
        assert_eq!(classify(Path::new("a/IMG_1.CR3")), Some(Kind::Raw));
        assert_eq!(classify(Path::new("x.HEIC")), Some(Kind::Image));
        assert_eq!(classify(Path::new("x.mov")), Some(Kind::Video));
        assert_eq!(classify(Path::new("x.txt")), None);
    }
}
