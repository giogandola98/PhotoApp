//! Miniature (griglia) e anteprime grandi (visualizzatore) per ogni formato.
//!
//! - JPEG/PNG/TIFF/WebP/GIF/BMP: decodifica con `image`.
//! - RAW: anteprima JPEG incorporata via `rawler` (veloce), altrimenti sviluppo completo.
//! - HEIC/HEIF: decodificatore Rust integrato (zune-heic), su ogni sistema;
//!   solo se non ce la fa `sips`/Quick Look su macOS o `ffmpeg` se presente.
//! - AVIF: `sips` su macOS, altrimenti `ffmpeg` se presente.
//! - Video: Quick Look su macOS, altrimenti un fotogramma con `ffmpeg` se presente.

use crate::meta::Kind;
use crate::tr;
use anyhow::{anyhow, bail, Context, Result};
use image::{imageops::FilterType, DynamicImage, ImageDecoder, ImageReader};
use std::path::Path;
use std::process::Command;

pub const THUMB_SIZE: u32 = 512;
/// Miniature piccole per le celle della griglia fino a ~128 px (schermi Retina).
pub const SMALL_THUMB: u32 = 256;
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

/// HEIC/HEIF in puro Rust (zune-heic). Rotazione, specchio e ritaglio del
/// contenitore (`irot`, `imir`, `clap`) sono già applicati dal decodificatore:
/// l'orientamento EXIF va ignorato, come fanno libheif e Apple. Solo il
/// decodificatore software: quello via VideoToolbox (macOS) dà blocchi di
/// colore sbagliati su alcune foto.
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

/// JPEG ridotto già in decodifica (scala DCT 1/2, 1/4, 1/8): per miniature
/// e anteprime è molte volte più veloce che decodificare a piena risoluzione.
/// `orientation`: quella già nota (letta all'import o dal catalogo); se
/// manca si rilegge dall'EXIF del file.
fn decode_jpeg_scaled(path: &Path, max: u32, orientation: Option<u16>) -> Result<DynamicImage> {
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut img = decode_jpeg_reader_scaled(file, max)?;
    // Orientamento dall'EXIF del file stesso (come fa il decoder di `image`):
    // se chi chiama l'ha già letto non si analizza l'EXIF una seconda volta.
    let o = orientation.or_else(|| crate::meta::read(path, Kind::Image).orientation);
    img.apply_orientation(orientation_from_exif(o));
    Ok(img)
}

/// Decodifica JPEG ridotta in decodifica (lato lungo almeno `max` se la
/// foto è più grande), senza orientamento.
fn decode_jpeg_reader_scaled(r: impl std::io::Read, max: u32) -> Result<DynamicImage> {
    let mut dec = jpeg_decoder::Decoder::new(r);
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
    jpeg_pixels(px, dec.info().context("jpeg")?)
}

/// Pixel decodificati da `jpeg-decoder` come immagine: solo RGB e grigi,
/// gli unici formati che l'app scrive e che le fotocamere usano.
fn jpeg_pixels(px: Vec<u8>, info: jpeg_decoder::ImageInfo) -> Result<DynamicImage> {
    let (w, h) = (info.width as u32, info.height as u32);
    Ok(match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, px).context("jpeg rgb")?)
        }
        jpeg_decoder::PixelFormat::L8 => {
            DynamicImage::ImageLuma8(image::GrayImage::from_raw(w, h, px).context("jpeg luma")?)
        }
        other => bail!("jpeg: formato {other:?} non gestito"),
    })
}

/// Box `uuid` dei CR3 che contiene l'anteprima `PRVW`.
const CR3_PRVW_UUID: [u8; 16] = [
    0xea, 0xf4, 0x2b, 0x5e, 0x1c, 0x98, 0x4b, 0x88, 0xb9, 0xfb, 0xb7, 0xdc, 0x40, 0x6e, 0x4d, 0x16,
];

/// Anteprima JPEG media (di solito 1620×1080) di un CR3 Canon, senza
/// orientamento. `rawler` legge solo il JPEG a piena risoluzione (24 MP e
/// oltre): questa è molte volte più veloce per miniature e visualizzatore.
/// Struttura (github.com/lclevy/canon_cr3): box `uuid` di primo livello con
/// `CR3_PRVW_UUID`, alcuni byte, poi il box `PRVW`: dimensione (4), "PRVW",
/// 4 byte, 2 byte, larghezza (2), altezza (2), 2 byte, lunghezza del JPEG (4)
/// e il JPEG. La posizione del tag si cerca invece di supporla, e il JPEG
/// deve cominciare con FF D8: se qualcosa non torna si usa `rawler`.
fn cr3_preview(path: &Path, max: u32) -> Result<Option<DynamicImage>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let mut off = 0u64;
    // Bastano i primi box: l'anteprima sta prima dei dati (`mdat`).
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
        // `off + 8 <= len`: la sottrazione non va sotto zero, e una
        // dimensione enorme (a 64 bit, dal file) non fa traboccare la somma.
        if size < head || size > len - off {
            bail!("cr3: box `{}` troncato", String::from_utf8_lossy(&kind));
        }
        if &kind == b"uuid" && size >= head + 16 + 24 {
            let mut id = [0u8; 16];
            f.read_exact(&mut id)?;
            if id == CR3_PRVW_UUID {
                // Testata del box PRVW entro i primi 64 byte dopo l'UUID.
                let body = off + head + 16;
                let n = (off + size - body).min(64) as usize;
                let mut w = vec![0u8; n];
                f.read_exact(&mut w)?;
                let t = w
                    .windows(4)
                    .position(|x| x == b"PRVW")
                    .filter(|&t| t >= 4 && t + 22 <= n)
                    .context("cr3: box PRVW mancante")?;
                let jpeg_len = u32::from_be_bytes(w[t + 16..t + 20].try_into()?) as u64;
                let start = body + (t + 20) as u64;
                if jpeg_len < 4
                    || start + jpeg_len > off + size
                    || w[t + 20..t + 22] != [0xff, 0xd8]
                {
                    bail!("cr3: anteprima PRVW non valida");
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
    // CR3 senza anteprima media (modelli vecchi): normale, nessun errore.
    Ok(None)
}

fn decode_raw(path: &Path, ext: &str, orientation: Option<u16>, want: u32) -> Result<DynamicImage> {
    let enough = want.min(1600);
    let long = |i: &DynamicImage| i.width().max(i.height());
    let mut img: Option<DynamicImage> = None;
    // CR3: l'anteprima media, che `rawler` non legge, prima di tutto il resto
    // e prima di aprire `rawler` (che potrebbe non conoscere il modello).
    // Solo per miniature e visualizzatore: l'export chiede la piena
    // risoluzione e non deve ricevere un'anteprima da 1620 px.
    if ext.eq_ignore_ascii_case("cr3") && want <= PREVIEW_SIZE {
        match cr3_preview(path, want) {
            Ok(Some(i)) if long(&i) >= enough => {
                let mut i = i;
                i.apply_orientation(orientation_from_exif(orientation));
                return Ok(i);
            }
            Ok(i) => img = i,
            Err(e) => log::warn!("anteprima CR3 di {} non usata: {e:#}", path.display()),
        }
    }
    let src = rawler::rawsource::RawSource::new(path)?;
    let dec = rawler::get_decoder(&src).map_err(|e| anyhow!("rawler: {e:?}"))?;
    let params = rawler::decoders::RawDecodeParams::default();
    // Prima le anteprime incorporate (millisecondi invece di secondi), dalla
    // più piccola alla più grande: ci si ferma alla prima abbastanza grande,
    // altrimenti si tiene la più grande trovata. La miniatura incorporata
    // (spesso 160 px) serve solo per richieste piccole; quella "full" è la
    // più costosa da leggere e viene per ultima.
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
    img.apply_orientation(orientation_from_exif(orientation));
    Ok(img)
}

/// Sviluppo completo del RAW (demosaicizzazione) — lento, usato come ultima
/// risorsa e per l'export. Il risultato "grezzo" è piatto e scuro: gli si dà
/// subito un aspetto di base, come fanno le fotocamere e Apple Foto.
pub fn develop_raw(path: &Path) -> Result<DynamicImage> {
    let raw = rawler::decode_file(path).map_err(|e| anyhow!("rawler decode: {e:?}"))?;
    let dev = rawler::imgop::develop::RawDevelop::default();
    let inter = dev
        .develop_intermediate(&raw)
        .map_err(|e| anyhow!("develop: {e:?}"))?;
    let img = inter.to_dynamic_image().context(tr!(DevelopEmpty))?;
    Ok(DynamicImage::ImageRgb8(raw_base_look(&img.into_rgb8())))
}

/// Aspetto di base per un RAW sviluppato: livelli automatici (punto del nero
/// e del bianco), esposizione portata a una luminosità media naturale, curva
/// a S leggera e un po' di saturazione. Le regolazioni dell'utente partono
/// da qui.
pub fn raw_base_look(src: &image::RgbImage) -> image::RgbImage {
    use rayon::prelude::*;
    // Istogramma della luminanza (a campione, basta per i percentili).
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
    // Livelli: niente ritagli aggressivi (al massimo il 6% del nero, e il
    // bianco non scende sotto il 60%).
    let black = pct(0.002).min(0.06);
    let white = pct(0.998).max(0.6).max(black + 0.2);
    let median = ((pct(0.5) - black) / (white - black)).clamp(0.02, 0.98);
    // Gamma che porta la mediana verso 0.42, con limiti per non stravolgere.
    let gamma = (0.42f32.ln() / median.ln()).clamp(0.55, 1.5);
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        let x = ((i as f32 / 255.0 - black) / (white - black))
            .clamp(0.0, 1.0)
            .powf(gamma);
        // Curva a S leggera.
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
        // Quick Look (già presente su ogni Mac): miniature di video e HEIC
        // senza dover installare ffmpeg.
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

/// Su Windows un programma a riga di comando (ffmpeg) lanciato da un'app
/// grafica apre una finestra di console per ogni miniatura: si evita.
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

/// Esegue un programma esterno con un tempo massimo: un file danneggiato non
/// deve bloccare un import (Quick Look, per esempio, può restare appeso).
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

/// Dopo quanto si riprova una miniatura fallita (es. ffmpeg installato poi).
const RETRY_FAILED_SECS: u64 = 24 * 3600;

fn failed_marker(thumb: &Path) -> std::path::PathBuf {
    let stem = thumb
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    thumb.with_file_name(format!("{stem}-failed"))
}

/// Ricorda che la miniatura di questo file non si è potuta generare.
pub fn mark_failed(thumb: &Path) {
    let m = failed_marker(thumb);
    if let Some(dir) = m.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(m, b"");
}

/// La miniatura è fallita da poco: inutile riprovare adesso.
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
    // qlmanage scrive "<nome file>.png" nella cartella indicata.
    let out = std::fs::read_dir(dir.path())?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "png"));
    match out {
        Some(p) if ok => Ok(image::open(p)?),
        _ => bail!(tr!(QuickLookFailed, path = path.display())),
    }
}

/// Produce un'immagine ridimensionata (lato lungo <= `max`).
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
            // HEIC con il decodificatore Rust integrato (nessun programma
            // esterno, anche su Windows e Linux); se non ce la fa, sips/Quick Look/ffmpeg.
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
    // Riduzione in due passi: veloce `thumbnail` fino a 2x, poi filtro di qualità.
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

/// Qualità delle miniature (512 e 256 px).
pub const THUMB_QUALITY: u8 = 80;
/// Qualità delle anteprime grandi del visualizzatore.
pub const PREVIEW_QUALITY: u8 = 90;

/// JPEG progressivo spento: vedi il test `optimized_huffman_shrinks_thumbnails`,
/// solo un confronto di dimensioni (anche con le tabelle di Huffman
/// ottimizzate, non più in uso).
const PROGRESSIVE: bool = false;

/// Codifica JPEG con crominanza 4:2:0 (come le fotocamere e i browser): a
/// parità di qualità percepita file molto più piccoli del 4:4:4. Usa i pixel
/// così come sono se il formato lo permette, senza copiarli.
pub fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
    let (w, h) = (u16::try_from(img.width())?, u16::try_from(img.height())?);
    let mut out = Vec::with_capacity(w as usize * h as usize / 4);
    let mut enc = Encoder::new(&mut out, quality.clamp(1, 100));
    enc.set_sampling_factor(SamplingFactor::R_4_2_0);
    // Tabelle di Huffman standard: con quelle ottimizzate di `jpeg-encoder`
    // il decodificatore di `image` (zune-jpeg) restituisce righe verdi al
    // posto della foto (vedi il test `cache_jpeg_decodes_with_image`).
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

/// Apre una miniatura della cache scritta dall'app.
/// Usa `jpeg-decoder`: le miniature create dalla 0.1.4 alla 0.1.5 hanno
/// tabelle di Huffman ottimizzate che il decodificatore di `image` legge
/// male (righe verdi). Niente ripiego su `image`, che rifarebbe lo stesso
/// errore senza dirlo: un formato inatteso è un errore.
pub fn open_cached(path: &Path) -> Result<DynamicImage> {
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut dec = jpeg_decoder::Decoder::new(file);
    let px = dec.decode()?;
    jpeg_pixels(px, dec.info().context("jpeg")?)
}

/// Salva un JPEG in modo atomico (file temporaneo e rinomina): chi legge
/// vede sempre il file vecchio o quello nuovo completo, mai uno a metà.
pub fn save_jpeg(img: &DynamicImage, dest: &Path, quality: u8) -> Result<()> {
    let dir = dest.parent().context(tr!(InvalidPath))?;
    std::fs::create_dir_all(dir)?;
    let bytes = encode_jpeg(img, quality)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut tmp, &bytes)?;
    tmp.persist(dest)?;
    Ok(())
}

/// Miniatura normale e piccola insieme, dalla stessa immagine già in
/// memoria (lato lungo `THUMB_SIZE`): la piccola non richiede di rileggere
/// e decodificare la grande.
pub fn save_thumb_pair(img: &DynamicImage, big: &Path, small: &Path) -> Result<()> {
    save_jpeg(img, big, THUMB_QUALITY)?;
    save_small(img, small)
}

/// Miniatura piccola (lato lungo `SMALL_THUMB`) da un'immagine in memoria.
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

/// Un file di cache utilizzabile: esiste e non è vuoto (un file a zero
/// byte resta da una scrittura interrotta su file system senza journaling).
pub fn usable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Riduce un'immagine già decodificata a lato lungo `max` (se più grande).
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
    fn heic_decodes_without_external_tools() {
        // Riferimento: lo stesso file convertito da macOS (sips).
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/small.heic");
        let img = decode_heic(&p).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (160, 90));
        for ((x, y), want) in [((80, 20), [56, 129, 187]), ((40, 70), [113, 148, 132])] {
            let got = img.get_pixel(x, y).0;
            for k in 0..3 {
                assert!(
                    (got[k] as i32 - want[k]).abs() <= 6,
                    "pixel {x},{y}: {got:?} invece di {want:?}"
                );
            }
        }
    }

    /// Codifica con o senza ottimizzazioni (per confrontare le dimensioni).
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
        // Foto vere se disponibili (sfondi di macOS), altrimenti un'immagine
        // sintetica con gradienti e dettaglio.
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
            "miniature ({} immagini, 512+256 px): standard {} B, Huffman ottimizzato {} B ({:+.1}%), + progressivo {} B ({:+.1}%)",
            imgs.len(),
            sums[0],
            sums[1],
            100.0 * (sums[1] as f64 / sums[0] as f64 - 1.0),
            sums[2],
            100.0 * (sums[2] as f64 / sums[0] as f64 - 1.0),
        );
        assert!(
            sums[1] < sums[0],
            "le tabelle ottimizzate devono ridurre le dimensioni"
        );
        // In uso le tabelle standard: quelle ottimizzate rendono i file
        // illeggibili per `image` (vedi `cache_jpeg_decodes_with_image`).
        let t = downscale(&imgs[0], THUMB_SIZE);
        assert_eq!(
            encode_jpeg(&t, THUMB_QUALITY).unwrap().len(),
            encode_variant(&t, THUMB_QUALITY, false, PROGRESSIVE)
        );
    }

    /// Differenza media per canale tra due immagini delle stesse dimensioni.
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
        // Le miniature si rileggono per le regolazioni e i ritagli dei volti:
        // con le tabelle di Huffman ottimizzate `image` dava righe verdi.
        let src = sky_like(512, 341);
        let bytes = encode_jpeg(&DynamicImage::ImageRgb8(src.clone()), THUMB_QUALITY).unwrap();
        let got = image::load_from_memory(&bytes).unwrap().to_rgb8();
        let d = mean_diff(&got, &src);
        assert!(d < 8.0, "differenza media {d:.1}");
        // Controprova: la stessa immagine con le tabelle ottimizzate dà
        // davvero il difetto, quindi il test sopra lo coglierebbe.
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
        // Miniatura come la scrivevano la 0.1.4 e la 0.1.5 (tabelle ottimizzate).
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
        assert!(d < 8.0, "differenza media {d:.1}");
    }

    #[test]
    fn raw_base_look_brightens_flat_dark_images() {
        // Immagine scura e piatta, come un RAW appena demosaicizzato.
        let src = image::RgbImage::from_fn(200, 100, |x, y| {
            let v = 10 + ((x + y) % 60) as u8;
            image::Rgb([v, v + 5, v])
        });
        let out = raw_base_look(&src);
        let mean = |img: &image::RgbImage| {
            img.pixels().map(|p| p.0[1] as f64).sum::<f64>() / img.pixels().len() as f64
        };
        assert!(mean(&out) > mean(&src) * 2.0, "più luminosa");
        let range = |img: &image::RgbImage| {
            let v: Vec<u8> = img.pixels().map(|p| p.0[1]).collect();
            v.iter().max().unwrap() - v.iter().min().unwrap()
        };
        assert!(range(&out) > range(&src) * 2, "più contrasto");
        // Un'immagine già ben esposta non viene stravolta.
        let ok = image::RgbImage::from_fn(256, 10, |x, _| image::Rgb([x as u8; 3]));
        let o2 = raw_base_look(&ok);
        assert!((mean(&o2) - mean(&ok)).abs() < 25.0);
    }

    /// CR3 sintetico: `ftyp`, un box qualunque, il box `uuid` con `PRVW` e
    /// infine `mdat`. `jpeg_len_delta` altera la lunghezza dichiarata.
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
        // Colore vicino a quello codificato: niente righe né dati spostati.
        let p = img.get_pixel(40, 20).0;
        assert!(
            (p[0] as i32 - 160).abs() <= 8 && (p[1] as i32 - 100).abs() <= 8,
            "{p:?}"
        );
    }

    #[test]
    fn cr3_preview_rejects_bad_files() {
        let jpeg = small_jpeg();
        // Lunghezza dichiarata oltre la fine del box.
        let f = fake_cr3(&jpeg, 1);
        assert!(cr3_preview(f.path(), 1600).is_err());
        // Dati che non cominciano con FF D8.
        let mut bad = jpeg.clone();
        bad[0] = 0;
        assert!(cr3_preview(fake_cr3(&bad, 0).path(), 1600).is_err());
        // Nessun box PRVW: nessuna anteprima, si userà `rawler`.
        let mut f = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut f, &[0, 0, 0, 16, b'f', b't', b'y', b'p', 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert!(cr3_preview(f.path(), 1600).unwrap().is_none());
        // Dimensione di box assurda, anche a 64 bit dopo un primo box:
        // nessun trabocco della somma.
        let mut f = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut f, &[0xff, 0xff, 0xff, 0xff, b'u', b'u', b'i', b'd']).unwrap();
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
