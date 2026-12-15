//! Thumbnails (grid) and large previews (viewer) for every format.
//!
//! - JPEG/PNG/TIFF/WebP/GIF/BMP: decoded with `image`.
//! - RAW: embedded JPEG preview via `rawler` (fast), otherwise a full develop.
//! - HEIC/HEIF: built-in Rust decoder (zune-heic), on every system; only if
//!   it fails, `sips`/Quick Look on macOS or `ffmpeg` if present.
//! - AVIF: `sips` on macOS, otherwise `ffmpeg` if present.
//! - Video: Quick Look on macOS, otherwise a frame via `ffmpeg` if present.

use crate::meta::Kind;
use crate::tr;
use anyhow::{anyhow, bail, Context, Result};
use image::{imageops::FilterType, DynamicImage, ImageDecoder, ImageReader};
use std::path::Path;
use std::process::Command;

pub const THUMB_SIZE: u32 = 512;
/// Small thumbnails for grid cells up to ~128 px (Retina screens).
pub const SMALL_THUMB: u32 = 256;
pub const PREVIEW_SIZE: u32 = 2560;

/// Formats the webview shows directly, without conversion.
pub fn browser_native(ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "png" | "webp" | "gif")
}

fn orientation_from_exif(o: Option<u16>) -> image::metadata::Orientation {
    o.and_then(|v| image::metadata::Orientation::from_exif(v as u8))
        .unwrap_or(image::metadata::Orientation::NoTransforms)
}

/// Rotates/mirrors `img` as the EXIF orientation `o` says (none or an
/// invalid value: unchanged).
pub(crate) fn apply_exif_orientation(img: &mut DynamicImage, o: Option<u16>) {
    img.apply_orientation(orientation_from_exif(o));
}

fn decode_with_image(path: &Path) -> Result<DynamicImage> {
    let mut dec = ImageReader::open(path)?
        .with_guessed_format()?
        .into_decoder()?;
    let orient = dec
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(dec)?;
    img.apply_orientation(orient);
    Ok(img)
}

/// HEIC/HEIF in pure Rust (zune-heic). The container's rotation, mirror and
/// crop (`irot`, `imir`, `clap`) are already applied by the decoder: the EXIF
/// orientation must be ignored, as libheif and Apple do. Software decoder
/// only: the VideoToolbox one (macOS) gives blocks of wrong color on some
/// photos.
pub fn decode_heic(path: &Path) -> Result<DynamicImage> {
    use zune_heic::zune_core::{
        bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions,
    };
    let data = std::fs::read(path)?;
    let opts = DecoderOptions::default()
        .hvec_set_use_videotoolbox(false)
        .set_max_width(1 << 16)
        .set_max_height(1 << 16);
    let mut dec = zune_heic::HeifDecoder::new_with_options(ZCursor::new(data.as_slice()), opts);
    let px = dec.decode().map_err(|e| anyhow!("heic: {e:?}"))?;
    let (w, h) = (
        dec.width().context(tr!(HeicNoWidth))? as u32,
        dec.height().context(tr!(HeicNoHeight))? as u32,
    );
    let cs = dec.colorspace().context(tr!(HeicNoColorSpace))?;
    Ok(match cs {
        ColorSpace::RGB => {
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, px).context("heic rgb")?)
        }
        ColorSpace::RGBA => {
            DynamicImage::ImageRgba8(image::RgbaImage::from_raw(w, h, px).context("heic rgba")?)
        }
        ColorSpace::Luma => {
            DynamicImage::ImageLuma8(image::GrayImage::from_raw(w, h, px).context("heic luma")?)
        }
        ColorSpace::LumaA => DynamicImage::ImageLumaA8(
            image::GrayAlphaImage::from_raw(w, h, px).context("heic luma+a")?,
        ),
        other => bail!(tr!(HeicColorSpace, cs = format!("{other:?}"))),
    })
}

/// JPEG downscaled while decoding (DCT scale 1/2, 1/4, 1/8): for thumbnails
/// and previews it is many times faster than decoding at full resolution.
/// `orientation`: the one already known (read at import or from the catalog);
/// if missing it is read again from the file's EXIF.
fn decode_jpeg_scaled(path: &Path, max: u32, orientation: Option<u16>) -> Result<DynamicImage> {
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut img = decode_jpeg_reader_scaled(file, max)?;
    // Orientation from the file's own EXIF (as the `image` decoder does): if
    // the caller already read it, the EXIF is not parsed a second time.
    let o = orientation.or_else(|| crate::meta::read(path, Kind::Image).orientation);
    apply_exif_orientation(&mut img, o);
    Ok(img)
}

/// JPEG decode downscaled while decoding (long side at least `max` if the
/// photo is larger), without orientation.
fn decode_jpeg_reader_scaled(r: impl std::io::Read, max: u32) -> Result<DynamicImage> {
    let mut dec = jpeg_decoder::Decoder::new(r);
    dec.read_info()?;
    let info = dec.info().context("jpeg: missing header")?;
    let (w, h) = (info.width as u32, info.height as u32);
    let long = w.max(h).max(1);
    if long > max {
        let rw = ((w as u64 * max as u64) / long as u64).max(1) as u16;
        let rh = ((h as u64 * max as u64) / long as u64).max(1) as u16;
        dec.scale(rw, rh)?;
    }
    let px = dec.decode()?;
    jpeg_pixels(px, dec.info().context("jpeg")?)
}

/// Pixels decoded by `jpeg-decoder` as an image: only RGB and grayscale,
/// the only formats the app writes and cameras use.
fn jpeg_pixels(px: Vec<u8>, info: jpeg_decoder::ImageInfo) -> Result<DynamicImage> {
    let (w, h) = (info.width as u32, info.height as u32);
    Ok(match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, px).context("jpeg rgb")?)
        }
        jpeg_decoder::PixelFormat::L8 => {
            DynamicImage::ImageLuma8(image::GrayImage::from_raw(w, h, px).context("jpeg luma")?)
        }
        other => bail!("jpeg: unsupported format {other:?}"),
    })
}

/// CR3 `uuid` box that holds the `PRVW` preview.
const CR3_PRVW_UUID: [u8; 16] = [
    0xea, 0xf4, 0x2b, 0x5e, 0x1c, 0x98, 0x4b, 0x88, 0xb9, 0xfb, 0xb7, 0xdc, 0x40, 0x6e, 0x4d, 0x16,
];

/// Medium JPEG preview (usually 1620×1080) of a Canon CR3, without
/// orientation. `rawler` only reads the full-resolution JPEG (24 MP and
/// more): this one is many times faster for thumbnails and the viewer.
/// Layout (github.com/lclevy/canon_cr3): top-level `uuid` box with
/// `CR3_PRVW_UUID`, some bytes, then the `PRVW` box: size (4), "PRVW",
/// 4 bytes, 2 bytes, width (2), height (2), 2 bytes, JPEG length (4) and
/// the JPEG. The tag position is searched for instead of assumed, and the
/// JPEG must start with FF D8: if anything is off, `rawler` is used.
fn cr3_preview(path: &Path, max: u32) -> Result<Option<DynamicImage>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let mut off = 0u64;
    // The first boxes are enough: the preview comes before the data (`mdat`).
    for _ in 0..16 {
        if off + 8 > len {
            break;
        }
        f.seek(SeekFrom::Start(off))?;
        let mut hdr = [0u8; 16];
        f.read_exact(&mut hdr[..8])?;
        let mut size = u32::from_be_bytes(hdr[..4].try_into()?) as u64;
        let kind: [u8; 4] = hdr[4..8].try_into()?;
        let mut head = 8u64;
        if size == 1 {
            f.read_exact(&mut hdr[8..16])?;
            size = u64::from_be_bytes(hdr[8..16].try_into()?);
            head = 16;
        }
        // `off + 8 <= len`: the subtraction does not go below zero, and a
        // huge size (64-bit, from the file) does not overflow the sum.
        if size < head || size > len - off {
            bail!("cr3: box `{}` truncated", String::from_utf8_lossy(&kind));
        }
        if &kind == b"uuid" && size >= head + 16 + 24 {
            let mut id = [0u8; 16];
            f.read_exact(&mut id)?;
            if id == CR3_PRVW_UUID {
                // PRVW box header within the first 64 bytes after the UUID.
                let body = off + head + 16;
                let n = (off + size - body).min(64) as usize;
                let mut w = vec![0u8; n];
                f.read_exact(&mut w)?;
                let t = w
                    .windows(4)
                    .position(|x| x == b"PRVW")
                    .filter(|&t| t >= 4 && t + 22 <= n)
                    .context("cr3: missing PRVW box")?;
                let jpeg_len = u32::from_be_bytes(w[t + 16..t + 20].try_into()?) as u64;
                let start = body + (t + 20) as u64;
                if jpeg_len < 4
                    || start + jpeg_len > off + size
                    || w[t + 20..t + 22] != [0xff, 0xd8]
                {
                    bail!("cr3: invalid PRVW preview");
                }
                f.seek(SeekFrom::Start(start))?;
                let r = std::io::BufReader::new((&mut f).take(jpeg_len));
                return decode_jpeg_reader_scaled(r, max).map(Some);
            }
        }
        if &kind == b"mdat" {
            break;
        }
        off += size;
    }
    // CR3 without a medium preview (old models): normal, not an error.
    Ok(None)
}

fn decode_raw(path: &Path, ext: &str, orientation: Option<u16>, want: u32) -> Result<DynamicImage> {
    let enough = want.min(1600);
    let long = |i: &DynamicImage| i.width().max(i.height());
    let mut img: Option<DynamicImage> = None;
    // CR3: the medium preview, which `rawler` does not read, before anything
    // else and before opening `rawler` (which may not know the model).
    // Only for thumbnails and the viewer: export asks for full resolution
    // and must not get a 1620 px preview.
    if ext.eq_ignore_ascii_case("cr3") && want <= PREVIEW_SIZE {
        match cr3_preview(path, want) {
            Ok(Some(i)) if long(&i) >= enough => {
                let mut i = i;
                apply_exif_orientation(&mut i, orientation);
                return Ok(i);
            }
            Ok(i) => img = i,
            Err(e) => log::warn!("CR3 preview of {} not used: {e:#}", path.display()),
        }
    }
    let src = rawler::rawsource::RawSource::new(path)?;
    let dec = rawler::get_decoder(&src).map_err(|e| anyhow!("rawler: {e:?}"))?;
    let params = rawler::decoders::RawDecodeParams::default();
    // Embedded previews first (milliseconds instead of seconds), from the
    // smallest to the largest: stop at the first one large enough, otherwise
    // keep the largest found. The embedded thumbnail (often 160 px) is only
    // for small requests; the "full" one is the most expensive to read and
    // comes last.
    for step in 0..3 {
        let got = match step {
            0 if want <= THUMB_SIZE => dec.thumbnail_image(&src, &params).ok().flatten(),
            0 => None,
            1 => dec.preview_image(&src, &params).ok().flatten(),
            _ => dec.full_image(&src, &params).ok().flatten(),
        };
        if let Some(g) = got {
            if img.as_ref().is_none_or(|i| long(&g) > long(i)) {
                img = Some(g);
            }
        }
        if img.as_ref().is_some_and(|i| long(i) >= enough) {
            break;
        }
    }
    let mut img = match img {
        Some(i) => i,
        None => develop_raw(path)?,
    };
    apply_exif_orientation(&mut img, orientation);
    Ok(img)
}

/// Full RAW develop (demosaicing): slow, used as a last resort and for
/// export. The "raw" result is flat and dark: it gets a base look right
/// away, as cameras and Apple Photos do.
pub fn develop_raw(path: &Path) -> Result<DynamicImage> {
    let raw = rawler::decode_file(path).map_err(|e| anyhow!("rawler decode: {e:?}"))?;
    let dev = rawler::imgop::develop::RawDevelop::default();
    let inter = dev
        .develop_intermediate(&raw)
        .map_err(|e| anyhow!("develop: {e:?}"))?;
    let img = inter.to_dynamic_image().context(tr!(DevelopEmpty))?;
    Ok(DynamicImage::ImageRgb8(raw_base_look(&img.into_rgb8())))
}

/// Base look for a developed RAW: auto levels (black and white point),
/// exposure brought to a natural mid brightness, a light S curve and a bit
/// of saturation. The user's adjustments start from here.
pub fn raw_base_look(src: &image::RgbImage) -> image::RgbImage {
    use rayon::prelude::*;
    // Luminance histogram (sampled, enough for the percentiles).
    let mut hist = [0u64; 256];
    let step = ((src.width() as u64 * src.height() as u64) / 400_000).max(1) as usize;
    for p in src.pixels().step_by(step) {
        let l = (0.2126 * p.0[0] as f32 + 0.7152 * p.0[1] as f32 + 0.0722 * p.0[2] as f32) as usize;
        hist[l.min(255)] += 1;
    }
    let total: u64 = hist.iter().sum::<u64>().max(1);
    let pct = |q: f64| {
        let target = (total as f64 * q) as u64;
        let mut acc = 0;
        for (i, &n) in hist.iter().enumerate() {
            acc += n;
            if acc > target {
                return i as f32 / 255.0;
            }
        }
        1.0
    };
    // Levels: no aggressive clipping (at most 6% for black, and white does
    // not go below 60%).
    let black = pct(0.002).min(0.06);
    let white = pct(0.998).max(0.6).max(black + 0.2);
    let median = ((pct(0.5) - black) / (white - black)).clamp(0.02, 0.98);
    // Gamma that moves the median toward 0.42, bounded to avoid distortion.
    let gamma = (0.42f32.ln() / median.ln()).clamp(0.55, 1.5);
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        let x = ((i as f32 / 255.0 - black) / (white - black))
            .clamp(0.0, 1.0)
            .powf(gamma);
        // Light S curve.
        let s = x * x * (3.0 - 2.0 * x);
        let y = x + 0.18 * (s - x);
        *v = (y.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }
    const SAT: f32 = 1.12;
    let mut out = image::RgbImage::new(src.width(), src.height());
    let w = src.width() as usize * 3;
    out.par_chunks_mut(w)
        .zip(src.par_chunks(w))
        .for_each(|(o, i)| {
            for (op, ip) in o
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(i.as_chunks::<3>().0)
            {
                let c = [
                    lut[ip[0] as usize] as f32,
                    lut[ip[1] as usize] as f32,
                    lut[ip[2] as usize] as f32,
                ];
                let g = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
                for k in 0..3 {
                    op[k] = (g + (c[k] - g) * SAT).clamp(0.0, 255.0) as u8;
                }
            }
        });
    out
}

fn via_command(path: &Path, max: u32, video: bool) -> Result<DynamicImage> {
    let out = tempfile::Builder::new().suffix(".jpg").tempfile()?;
    let out_path = out.path().to_path_buf();
    let mut ok = false;
    if cfg!(target_os = "macos") && !video {
        ok = run_with_timeout(
            Command::new("sips")
                .args(["-s", "format", "jpeg", "-Z", &max.to_string()])
                .arg(path)
                .arg("--out")
                .arg(&out_path),
            TOOL_TIMEOUT_SECS,
        );
    }
    if !ok && cfg!(target_os = "macos") {
        // Quick Look (already on every Mac): video and HEIC thumbnails
        // without having to install ffmpeg.
        if let Ok(img) = via_quicklook(path, max) {
            return Ok(img);
        }
    }
    if !ok {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-y", "-loglevel", "error"]);
        if video {
            cmd.args(["-ss", "0.5"]);
        }
        cmd.arg("-i")
            .arg(path)
            .args([
                "-frames:v",
                "1",
                "-vf",
                &format!("scale='min({max},iw)':-2"),
            ])
            .arg(&out_path);
        no_console_window(&mut cmd);
        ok = run_with_timeout(&mut cmd, TOOL_TIMEOUT_SECS);
    }
    if !ok {
        bail!(tr!(NoConverter, path = path.display()));
    }
    Ok(image::open(&out_path)?)
}

/// On Windows a command-line program (ffmpeg) launched by a GUI app opens a
/// console window for every thumbnail: avoid it.
fn no_console_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Runs an external program with a time limit: a damaged file must not
/// block an import (Quick Look, for example, can hang).
fn run_with_timeout(cmd: &mut Command, secs: u64) -> bool {
    use std::process::Stdio;
    let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

const TOOL_TIMEOUT_SECS: u64 = 30;

/// How long before a failed thumbnail is retried (e.g. ffmpeg installed later).
const RETRY_FAILED_SECS: u64 = 24 * 3600;

fn failed_marker(thumb: &Path) -> std::path::PathBuf {
    let stem = thumb
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    thumb.with_file_name(format!("{stem}-failed"))
}

/// Records that this file's thumbnail could not be generated.
pub fn mark_failed(thumb: &Path) {
    let m = failed_marker(thumb);
    if let Some(dir) = m.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(m, b"");
}

/// The thumbnail failed recently: no point retrying now.
pub fn recently_failed(thumb: &Path) -> bool {
    std::fs::metadata(failed_marker(thumb))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs() < RETRY_FAILED_SECS)
}

fn via_quicklook(path: &Path, max: u32) -> Result<DynamicImage> {
    let dir = tempfile::tempdir()?;
    let ok = run_with_timeout(
        Command::new("qlmanage")
            .args(["-t", "-s", &max.to_string(), "-o"])
            .arg(dir.path())
            .arg(path),
        TOOL_TIMEOUT_SECS,
    );
    // qlmanage writes "<file name>.png" into the given folder.
    let out = std::fs::read_dir(dir.path())?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "png"));
    match out {
        Some(p) if ok => Ok(image::open(p)?),
        _ => bail!(tr!(QuickLookFailed, path = path.display())),
    }
}

/// Produces a resized image (long side <= `max`).
pub fn render(
    path: &Path,
    kind: Kind,
    ext: &str,
    orientation: Option<u16>,
    max: u32,
) -> Result<DynamicImage> {
    let img = match kind {
        Kind::Raw => decode_raw(path, ext, orientation, max)?,
        Kind::Video => via_command(path, max, true)?,
        Kind::Image => match ext {
            // HEIC with the built-in Rust decoder (no external program, also
            // on Windows and Linux); if it fails, sips/Quick Look/ffmpeg.
            "heic" | "heif" => decode_heic(path).or_else(|_| via_command(path, max, false))?,
            "avif" => via_command(path, max, false)?,
            "jpg" | "jpeg" | "jpe" | "jfif" if max <= PREVIEW_SIZE => {
                decode_jpeg_scaled(path, max, orientation).or_else(|_| decode_with_image(path))?
            }
            _ => decode_with_image(path)?,
        },
    };
    if img.width().max(img.height()) <= max {
        return Ok(img);
    }
    // Two-step downscale: fast `thumbnail` down to 2x, then a quality filter.
    let (w, h) = (img.width(), img.height());
    let scale = max as f64 / w.max(h) as f64;
    let (tw, th) = (
        ((w as f64) * scale).round() as u32,
        ((h as f64) * scale).round() as u32,
    );
    let img = if w > tw * 3 {
        img.thumbnail(tw * 2, th * 2)
    } else {
        img
    };
    Ok(img.resize(tw.max(1), th.max(1), FilterType::CatmullRom))
}

/// Thumbnail quality (512 and 256 px).
pub const THUMB_QUALITY: u8 = 80;
/// Quality of the viewer's large previews.
pub const PREVIEW_QUALITY: u8 = 90;

/// Progressive JPEG off: see the test `optimized_huffman_shrinks_thumbnails`,
/// only a size comparison (also with optimized Huffman tables, no longer in
/// use).
const PROGRESSIVE: bool = false;

/// JPEG encode with 4:2:0 chroma (like cameras and browsers): at the same
/// perceived quality, files much smaller than 4:4:4. Uses the pixels as they
/// are if the format allows, without copying them.
pub fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
    let (w, h) = (u16::try_from(img.width())?, u16::try_from(img.height())?);
    let mut out = Vec::with_capacity(w as usize * h as usize / 4);
    let mut enc = Encoder::new(&mut out, quality.clamp(1, 100));
    enc.set_sampling_factor(SamplingFactor::R_4_2_0);
    // Standard Huffman tables: with the optimized ones from `jpeg-encoder`
    // the `image` decoder (zune-jpeg) returns green stripes instead of the
    // photo (see the test `cache_jpeg_decodes_with_image`).
    enc.set_optimized_huffman_tables(false);
    enc.set_progressive(PROGRESSIVE);
    let converted;
    let (data, color): (&[u8], ColorType) = match img {
        DynamicImage::ImageRgb8(i) => (i.as_raw(), ColorType::Rgb),
        DynamicImage::ImageRgba8(i) => (i.as_raw(), ColorType::Rgba),
        DynamicImage::ImageLuma8(i) => (i.as_raw(), ColorType::Luma),
        other => {
            converted = other.to_rgb8();
            (converted.as_raw(), ColorType::Rgb)
        }
    };
    enc.encode(data, w, h, color)
        .map_err(|e| anyhow!("jpeg: {e}"))?;
    Ok(out)
}

/// Opens a cache thumbnail written by the app.
/// Uses `jpeg-decoder`: thumbnails created by 0.1.4 through 0.1.5 have
/// optimized Huffman tables that the `image` decoder reads wrong (green
/// stripes). No fallback to `image`, which would repeat the same mistake
/// silently: an unexpected format is an error.
pub fn open_cached(path: &Path) -> Result<DynamicImage> {
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut dec = jpeg_decoder::Decoder::new(file);
    let px = dec.decode()?;
    jpeg_pixels(px, dec.info().context("jpeg")?)
}

/// Saves a JPEG atomically (temporary file and rename): readers always see
/// either the old file or the complete new one, never a half-written one.
pub fn save_jpeg(img: &DynamicImage, dest: &Path, quality: u8) -> Result<()> {
    let dir = dest.parent().context(tr!(InvalidPath))?;
    std::fs::create_dir_all(dir)?;
    let bytes = encode_jpeg(img, quality)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut tmp, &bytes)?;
    tmp.persist(dest)?;
    Ok(())
}

/// Normal and small thumbnail together, from the same image already in
/// memory (long side `THUMB_SIZE`): the small one does not require reading
/// and decoding the big one again.
pub fn save_thumb_pair(img: &DynamicImage, big: &Path, small: &Path) -> Result<()> {
    save_jpeg(img, big, THUMB_QUALITY)?;
    save_small(img, small)
}

/// Small thumbnail (long side `SMALL_THUMB`) from an in-memory image.
pub fn save_small(img: &DynamicImage, small: &Path) -> Result<()> {
    if img.width().max(img.height()) > SMALL_THUMB {
        save_jpeg(
            &img.thumbnail(SMALL_THUMB, SMALL_THUMB),
            small,
            THUMB_QUALITY,
        )
    } else {
        save_jpeg(img, small, THUMB_QUALITY)
    }
}

/// A usable cache file: it exists and is not empty (a zero-byte file is left
/// by an interrupted write on file systems without journaling).
pub fn usable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Downscales an already decoded image to long side `max` (if larger).
pub fn downscale(img: &DynamicImage, max: u32) -> DynamicImage {
    if img.width().max(img.height()) <= max {
        return img.clone();
    }
    img.resize(max, max, FilterType::CatmullRom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exif_orientation_rotates_or_leaves_alone() {
        let img = || DynamicImage::new_rgb8(4, 2);
        let dims = |o| {
            let mut i = img();
            apply_exif_orientation(&mut i, o);
            (i.width(), i.height())
        };
        assert_eq!(dims(None), (4, 2));
        assert_eq!(dims(Some(1)), (4, 2));
        assert_eq!(dims(Some(3)), (4, 2));
        assert_eq!(dims(Some(6)), (2, 4));
        assert_eq!(dims(Some(8)), (2, 4));
        // Invalid value: unchanged.
        assert_eq!(dims(Some(42)), (4, 2));
    }

    #[test]
    fn heic_decodes_without_external_tools() {
        // Reference: the same file converted by macOS (sips).
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/small.heic");
        let img = decode_heic(&p).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (160, 90));
        for ((x, y), want) in [((80, 20), [56, 129, 187]), ((40, 70), [113, 148, 132])] {
            let got = img.get_pixel(x, y).0;
            for k in 0..3 {
                assert!(
                    (got[k] as i32 - want[k]).abs() <= 6,
                    "pixel {x},{y}: {got:?} instead of {want:?}"
                );
            }
        }
    }

    /// Encodes with or without optimizations (to compare sizes).
    fn encode_variant(img: &DynamicImage, quality: u8, optimize: bool, progressive: bool) -> usize {
        use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
        let rgb = img.to_rgb8();
        let mut out = Vec::new();
        let mut enc = Encoder::new(&mut out, quality);
        enc.set_sampling_factor(SamplingFactor::R_4_2_0);
        enc.set_optimized_huffman_tables(optimize);
        enc.set_progressive(progressive);
        enc.encode(
            rgb.as_raw(),
            rgb.width() as u16,
            rgb.height() as u16,
            ColorType::Rgb,
        )
        .unwrap();
        out.len()
    }

    #[test]
    fn optimized_huffman_shrinks_thumbnails() {
        // Real photos if available (macOS wallpapers), otherwise a synthetic
        // image with gradients and detail.
        let mut imgs: Vec<DynamicImage> = std::fs::read_dir("/System/Library/Desktop Pictures")
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("heic"))
            })
            .take(4)
            .filter_map(|p| decode_heic(&p).ok())
            .collect();
        if imgs.is_empty() {
            imgs.push(DynamicImage::ImageRgb8(image::RgbImage::from_fn(
                1600,
                1200,
                |x, y| {
                    let n = ((x * 7919 + y * 104729) % 31) as u8;
                    image::Rgb([(x / 7) as u8 ^ n, (y / 5) as u8, ((x + y) / 13) as u8])
                },
            )));
        }
        let mut sums = [0usize; 3];
        for img in &imgs {
            for (size, q) in [(THUMB_SIZE, THUMB_QUALITY), (SMALL_THUMB, THUMB_QUALITY)] {
                let t = downscale(img, size);
                sums[0] += encode_variant(&t, q, false, false);
                sums[1] += encode_variant(&t, q, true, false);
                sums[2] += encode_variant(&t, q, true, true);
            }
        }
        eprintln!(
            "thumbnails ({} images, 512+256 px): standard {} B, optimized Huffman {} B ({:+.1}%), + progressive {} B ({:+.1}%)",
            imgs.len(),
            sums[0],
            sums[1],
            100.0 * (sums[1] as f64 / sums[0] as f64 - 1.0),
            sums[2],
            100.0 * (sums[2] as f64 / sums[0] as f64 - 1.0),
        );
        assert!(sums[1] < sums[0], "optimized tables must reduce the size");
        // Standard tables in use: the optimized ones make the files
        // unreadable for `image` (see `cache_jpeg_decodes_with_image`).
        let t = downscale(&imgs[0], THUMB_SIZE);
        assert_eq!(
            encode_jpeg(&t, THUMB_QUALITY).unwrap().len(),
            encode_variant(&t, THUMB_QUALITY, false, PROGRESSIVE)
        );
    }

    /// Mean per-channel difference between two images of the same size.
    fn mean_diff(a: &image::RgbImage, b: &image::RgbImage) -> f64 {
        assert_eq!(a.dimensions(), b.dimensions());
        let sum: u64 = a
            .as_raw()
            .iter()
            .zip(b.as_raw())
            .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64)
            .sum();
        sum as f64 / a.as_raw().len() as f64
    }

    fn sky_like(w: u32, h: u32) -> image::RgbImage {
        image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([(150 + (y / 4) % 40) as u8, (170 + (x / 7) % 30) as u8, 220])
        })
    }

    #[test]
    fn cache_jpeg_decodes_with_image() {
        // Thumbnails are read back for adjustments and face crops: with
        // optimized Huffman tables `image` gave green stripes.
        let src = sky_like(512, 341);
        let bytes = encode_jpeg(&DynamicImage::ImageRgb8(src.clone()), THUMB_QUALITY).unwrap();
        let got = image::load_from_memory(&bytes).unwrap().to_rgb8();
        let d = mean_diff(&got, &src);
        assert!(d < 8.0, "mean difference {d:.1}");
        // Counter-check: the same image with optimized tables really shows
        // the defect, so the test above would catch it.
        let mut opt = Vec::new();
        let mut enc = jpeg_encoder::Encoder::new(&mut opt, THUMB_QUALITY);
        enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
        enc.set_optimized_huffman_tables(true);
        enc.encode(src.as_raw(), 512, 341, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let bad = image::load_from_memory(&opt).map(|i| mean_diff(&i.to_rgb8(), &src));
        assert!(bad.as_ref().map_or(true, |d| *d > 8.0), "{bad:?}");
    }

    #[test]
    fn open_cached_reads_old_optimized_thumbnails() {
        // Thumbnail as 0.1.4 and 0.1.5 wrote it (optimized tables).
        use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
        let src = sky_like(512, 341);
        let mut bytes = Vec::new();
        let mut enc = Encoder::new(&mut bytes, THUMB_QUALITY);
        enc.set_sampling_factor(SamplingFactor::R_4_2_0);
        enc.set_optimized_huffman_tables(true);
        enc.encode(src.as_raw(), 512, 341, ColorType::Rgb).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jpg");
        std::fs::write(&p, &bytes).unwrap();
        let got = open_cached(&p).unwrap().to_rgb8();
        let d = mean_diff(&got, &src);
        assert!(d < 8.0, "mean difference {d:.1}");
    }

    #[test]
    fn raw_base_look_brightens_flat_dark_images() {
        // Dark, flat image, like a freshly demosaiced RAW.
        let src = image::RgbImage::from_fn(200, 100, |x, y| {
            let v = 10 + ((x + y) % 60) as u8;
            image::Rgb([v, v + 5, v])
        });
        let out = raw_base_look(&src);
        let mean = |img: &image::RgbImage| {
            img.pixels().map(|p| p.0[1] as f64).sum::<f64>() / img.pixels().len() as f64
        };
        assert!(mean(&out) > mean(&src) * 2.0, "brighter");
        let range = |img: &image::RgbImage| {
            let v: Vec<u8> = img.pixels().map(|p| p.0[1]).collect();
            v.iter().max().unwrap() - v.iter().min().unwrap()
        };
        assert!(range(&out) > range(&src) * 2, "more contrast");
        // An already well-exposed image is not distorted.
        let ok = image::RgbImage::from_fn(256, 10, |x, _| image::Rgb([x as u8; 3]));
        let o2 = raw_base_look(&ok);
        assert!((mean(&o2) - mean(&ok)).abs() < 25.0);
    }

    /// Synthetic CR3: `ftyp`, an arbitrary box, the `uuid` box with `PRVW`
    /// and finally `mdat`. `jpeg_len_delta` alters the declared length.
    fn fake_cr3(jpeg: &[u8], jpeg_len_delta: i64) -> tempfile::NamedTempFile {
        use std::io::Write;
        let boxed = |kind: &[u8; 4], body: &[u8]| {
            let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(kind);
            b.extend_from_slice(body);
            b
        };
        let mut prvw = ((jpeg.len() + 24) as u32).to_be_bytes().to_vec();
        prvw.extend_from_slice(b"PRVW");
        prvw.extend_from_slice(&0u32.to_be_bytes());
        prvw.extend_from_slice(&1u16.to_be_bytes());
        prvw.extend_from_slice(&64u16.to_be_bytes());
        prvw.extend_from_slice(&48u16.to_be_bytes());
        prvw.extend_from_slice(&1u16.to_be_bytes());
        let declared = (jpeg.len() as i64 + jpeg_len_delta) as u32;
        prvw.extend_from_slice(&declared.to_be_bytes());
        prvw.extend_from_slice(jpeg);
        let mut uuid = CR3_PRVW_UUID.to_vec();
        uuid.extend_from_slice(&[0; 8]);
        uuid.extend_from_slice(&prvw);
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(&boxed(b"ftyp", b"crx \0\0\0\x01crx isom"))
            .unwrap();
        f.write_all(&boxed(b"moov", &[0; 32])).unwrap();
        f.write_all(&boxed(b"uuid", &uuid)).unwrap();
        f.write_all(&boxed(b"mdat", &[0; 16])).unwrap();
        f.flush().unwrap();
        f
    }

    fn small_jpeg() -> Vec<u8> {
        let img =
            image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([x as u8 * 4, y as u8 * 5, 90]));
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90)
            .encode(img.as_raw(), 64, 48, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        out
    }

    #[test]
    fn cr3_preview_reads_prvw_box() {
        let f = fake_cr3(&small_jpeg(), 0);
        let img = cr3_preview(f.path(), 1600).unwrap().unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (64, 48));
        // Color close to the encoded one: no stripes or shifted data.
        let p = img.get_pixel(40, 20).0;
        assert!(
            (p[0] as i32 - 160).abs() <= 8 && (p[1] as i32 - 100).abs() <= 8,
            "{p:?}"
        );
    }

    #[test]
    fn cr3_preview_rejects_bad_files() {
        let jpeg = small_jpeg();
        // Declared length past the end of the box.
        let f = fake_cr3(&jpeg, 1);
        assert!(cr3_preview(f.path(), 1600).is_err());
        // Data that does not start with FF D8.
        let mut bad = jpeg.clone();
        bad[0] = 0;
        assert!(cr3_preview(fake_cr3(&bad, 0).path(), 1600).is_err());
        // No PRVW box: no preview, `rawler` will be used.
        let mut f = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(
            &mut f,
            &[0, 0, 0, 16, b'f', b't', b'y', b'p', 0, 0, 0, 0, 0, 0, 0, 0],
        )
        .unwrap();
        assert!(cr3_preview(f.path(), 1600).unwrap().is_none());
        // Absurd box size, also 64-bit after a first box: no overflow of
        // the sum.
        let mut f = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut f, &[0xff, 0xff, 0xff, 0xff, b'u', b'u', b'i', b'd'])
            .unwrap();
        assert!(cr3_preview(f.path(), 1600).is_err());
        let mut f = tempfile::NamedTempFile::new().unwrap();
        let mut b = vec![0, 0, 0, 16, b'f', b't', b'y', b'p', 0, 0, 0, 0, 0, 0, 0, 0];
        b.extend_from_slice(&[0, 0, 0, 1, b'u', b'u', b'i', b'd']);
        b.extend_from_slice(&(u64::MAX - 10).to_be_bytes());
        b.extend_from_slice(&[0; 16]);
        std::io::Write::write_all(&mut f, &b).unwrap();
        assert!(cr3_preview(f.path(), 1600).is_err());
    }
}
