//! Miniature (griglia) e anteprime grandi (visualizzatore) per ogni formato.
//!
//! - JPEG/PNG/TIFF/WebP/GIF/BMP: decodifica con `image`.
//! - RAW: anteprima JPEG incorporata via `rawler` (veloce), altrimenti sviluppo completo.
//! - HEIC/AVIF: `sips` su macOS, altrimenti `ffmpeg` se presente.
//! - Video: fotogramma con `ffmpeg` se presente.

use crate::meta::Kind;
use anyhow::{anyhow, bail, Context, Result};
use image::{imageops::FilterType, DynamicImage, ImageDecoder, ImageReader};
use std::path::Path;
use std::process::Command;

pub const THUMB_SIZE: u32 = 512;
pub const PREVIEW_SIZE: u32 = 2560;

/// Formati che il webview mostra direttamente senza conversione.
pub fn browser_native(ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "png" | "webp" | "gif")
}

pub(crate) fn orientation_from_exif(o: Option<u16>) -> image::metadata::Orientation {
    o.and_then(|v| image::metadata::Orientation::from_exif(v as u8))
        .unwrap_or(image::metadata::Orientation::NoTransforms)
}

fn decode_with_image(path: &Path) -> Result<DynamicImage> {
    let mut dec = ImageReader::open(path)?.with_guessed_format()?.into_decoder()?;
    let orient = dec.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(dec)?;
    img.apply_orientation(orient);
    Ok(img)
}

/// JPEG ridotto già in decodifica (scala DCT 1/2, 1/4, 1/8): per miniature
/// e anteprime è molte volte più veloce che decodificare a piena risoluzione.
fn decode_jpeg_scaled(path: &Path, max: u32) -> Result<DynamicImage> {
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut dec = jpeg_decoder::Decoder::new(file);
    dec.read_info()?;
    let info = dec.info().context("jpeg: intestazione mancante")?;
    let (w, h) = (info.width as u32, info.height as u32);
    let long = w.max(h).max(1);
    if long > max {
        let rw = ((w as u64 * max as u64) / long as u64).max(1) as u16;
        let rh = ((h as u64 * max as u64) / long as u64).max(1) as u16;
        dec.scale(rw, rh)?;
    }
    let px = dec.decode()?;
    let info = dec.info().context("jpeg")?;
    let (w, h) = (info.width as u32, info.height as u32);
    let mut img = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, px).context("jpeg rgb")?),
        jpeg_decoder::PixelFormat::L8 => DynamicImage::ImageLuma8(image::GrayImage::from_raw(w, h, px).context("jpeg luma")?),
        other => bail!("jpeg: formato {other:?} non gestito dal percorso veloce"),
    };
    // Orientamento dall'EXIF del file stesso (come fa il decoder di `image`).
    img.apply_orientation(orientation_from_exif(crate::meta::read(path, Kind::Image).orientation));
    Ok(img)
}

fn decode_raw(path: &Path, orientation: Option<u16>, want: u32) -> Result<DynamicImage> {
    let src = rawler::rawsource::RawSource::new(path)?;
    let dec = rawler::get_decoder(&src).map_err(|e| anyhow!("rawler: {e:?}"))?;
    let params = rawler::decoders::RawDecodeParams::default();
    // Prima prova le anteprime incorporate (millisecondi invece di secondi).
    let mut img = None;
    if want <= THUMB_SIZE {
        img = dec.thumbnail_image(&src, &params).ok().flatten().filter(|i| i.width().max(i.height()) >= 256);
    }
    if img.is_none() {
        img = dec.preview_image(&src, &params).ok().flatten();
    }
    if img.as_ref().map(|i| i.width().max(i.height()) < want.min(1600)).unwrap_or(true) {
        if let Ok(Some(full)) = dec.full_image(&src, &params) {
            img = Some(full);
        }
    }
    let mut img = match img {
        Some(i) => i,
        None => develop_raw(path)?,
    };
    img.apply_orientation(orientation_from_exif(orientation));
    Ok(img)
}

/// Sviluppo completo del RAW (demosaicizzazione) — lento, usato come ultima risorsa.
pub fn develop_raw(path: &Path) -> Result<DynamicImage> {
    let raw = rawler::decode_file(path).map_err(|e| anyhow!("rawler decode: {e:?}"))?;
    let dev = rawler::imgop::develop::RawDevelop::default();
    let inter = dev.develop_intermediate(&raw).map_err(|e| anyhow!("develop: {e:?}"))?;
    inter.to_dynamic_image().context("develop: immagine vuota")
}

fn via_command(path: &Path, max: u32, video: bool) -> Result<DynamicImage> {
    let out = tempfile::Builder::new().suffix(".jpg").tempfile()?;
    let out_path = out.path().to_path_buf();
    let mut ok = false;
    if cfg!(target_os = "macos") && !video {
        ok = Command::new("sips")
            .args(["-s", "format", "jpeg", "-Z", &max.to_string()])
            .arg(path)
            .arg("--out")
            .arg(&out_path)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    }
    if !ok {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-y", "-loglevel", "error"]);
        if video {
            cmd.args(["-ss", "0.5"]);
        }
        ok = cmd
            .arg("-i")
            .arg(path)
            .args(["-frames:v", "1", "-vf", &format!("scale='min({max},iw)':-2")])
            .arg(&out_path)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    }
    if !ok {
        bail!("nessun convertitore disponibile per {}", path.display());
    }
    Ok(image::open(&out_path)?)
}

/// Produce un'immagine ridimensionata (lato lungo <= `max`).
pub fn render(path: &Path, kind: Kind, ext: &str, orientation: Option<u16>, max: u32) -> Result<DynamicImage> {
    let img = match kind {
        Kind::Raw => decode_raw(path, orientation, max)?,
        Kind::Video => via_command(path, max, true)?,
        Kind::Image => match ext {
            "heic" | "heif" | "avif" => via_command(path, max, false)?,
            "jpg" | "jpeg" | "jpe" | "jfif" if max <= PREVIEW_SIZE => {
                decode_jpeg_scaled(path, max).or_else(|_| decode_with_image(path))?
            }
            _ => decode_with_image(path)?,
        },
    };
    if img.width().max(img.height()) <= max {
        return Ok(img);
    }
    // Riduzione in due passi: veloce `thumbnail` fino a 2x, poi filtro di qualità.
    let (w, h) = (img.width(), img.height());
    let scale = max as f64 / w.max(h) as f64;
    let (tw, th) = (((w as f64) * scale).round() as u32, ((h as f64) * scale).round() as u32);
    let img = if w > tw * 3 { img.thumbnail(tw * 2, th * 2) } else { img };
    Ok(img.resize(tw.max(1), th.max(1), FilterType::CatmullRom))
}

pub fn save_jpeg(img: &DynamicImage, dest: &Path, quality: u8) -> Result<()> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let rgb = img.to_rgb8();
    let tmp = tempfile::NamedTempFile::new_in(dest.parent().unwrap())?;
    {
        let mut w = std::io::BufWriter::new(tmp.as_file());
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut w, quality);
        rgb.write_with_encoder(enc)?;
    }
    tmp.persist(dest)?;
    Ok(())
}
