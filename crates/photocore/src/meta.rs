//! Estrazione metadati (data, GPS, fotocamera, dimensioni) da foto, RAW e video.

use chrono::{NaiveDateTime, TimeZone};
use nom_exif::{Exif, ExifIter, ExifTag, MediaParser, MediaSource, TrackInfo, TrackInfoTag};
use std::path::Path;

pub const IMAGE_EXT: &[&str] = &["jpg", "jpeg", "png", "tif", "tiff", "webp", "gif", "heic", "heif", "avif", "bmp"];
pub const RAW_EXT: &[&str] = &[
    "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "raf", "orf", "rw2", "pef", "dng",
    "srw", "3fr", "iiq", "erf", "kdc", "dcr", "mrw", "raw", "rwl", "x3f",
];
pub const VIDEO_EXT: &[&str] = &["mov", "mp4", "m4v", "avi", "mkv", "3gp", "mts", "m2ts", "webm"];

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
    path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase())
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
    s.map(|v| v.trim_matches(char::from(0)).trim().to_string()).filter(|v| !v.is_empty())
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
    if lat.is_finite() && lon.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0 && !(lat == 0.0 && lon == 0.0) {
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
        exif.get(t).and_then(|v| {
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
    m.user_comment = exif.get(ExifTag::UserComment).and_then(|v| {
        v.as_str().map(str::to_string).or_else(|| {
            // Spesso è binario: 8 byte di codifica, poi il testo.
            v.as_u8array().map(|b| String::from_utf8_lossy(b.get(8..).unwrap_or(b)).into_owned())
        })
    }).and_then(|c| clean(Some(&c)));
    for tag in [ExifTag::DateTimeOriginal, ExifTag::CreateDate, ExifTag::ModifyDate] {
        if let Some((naive, off)) = exif.get(tag).and_then(|v| v.as_time_components()) {
            m.taken_at = Some(naive_secs(naive));
            m.tz_offset = off.map(|o| o.local_minus_utc());
            break;
        }
    }
    let dim = |t| exif.get(t).and_then(|v| v.as_u32().or_else(|| v.as_u16().map(u32::from)));
    m.width = dim(ExifTag::ExifImageWidth).or_else(|| dim(ExifTag::ImageWidth));
    m.height = dim(ExifTag::ExifImageHeight).or_else(|| dim(ExifTag::ImageHeight));
    if let Ok(Some(gps)) = exif.get_gps_info() {
        let deg = |l: &nom_exif::LatLng| l.0.as_float() + l.1.as_float() / 60.0 + l.2.as_float() / 3600.0;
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
    if let Some((naive, off)) = info.get(TrackInfoTag::CreateDate).and_then(|v| v.as_time_components()) {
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
    let Ok(src) = rawler::rawsource::RawSource::new(path) else { return };
    let Ok(dec) = rawler::get_decoder(&src) else { return };
    let Ok(md) = dec.raw_metadata(&src, &rawler::decoders::RawDecodeParams::default()) else { return };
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
                        .map(|(r, d)| if r.d == 0 { 0.0 } else { r.n as f64 / r.d as f64 / d })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso6709() {
        assert_eq!(parse_iso6709("+27.1281+100.2508+000.000/"), Some((27.1281, 100.2508)));
        assert_eq!(parse_iso6709("-33.8688+151.2093/"), Some((-33.8688, 151.2093)));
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
