//! Configurable export: identical originals or converted photos (JPEG/PNG,
//! with the edits), subfolders by date or album, XMP files with the metadata
//! that lives only in the catalog, file date equal to the capture date.

use crate::db::AssetDetail;
use crate::edits::{self, Adjustments};
use crate::library::Library;
use crate::tr;
use anyhow::Result;
use image::DynamicImage;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    /// The original file, bit-for-bit identical (verified).
    #[default]
    Original,
    Jpeg,
    Png,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Folders {
    #[default]
    Flat,
    /// YYYY/MM
    Date,
    /// One folder per album (the first in alphabetical order), "No album" for the rest.
    Album,
}

/// Which version of each item to export.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Version {
    /// The original, without any edit (in the chosen format).
    #[default]
    Original,
    /// The edited version where there is one (the app's adjustments applied,
    /// or the render made in Apple Photos), the original elsewhere.
    Edited,
    /// The original and, next to it, the edited version where there is one,
    /// as "<name> (edited).<ext>" in the app's language.
    Both,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ExportOptions {
    pub format: Format,
    /// Original, edited version or both. With `Format::Original` an edited
    /// photo whose edits are the app's adjustments comes out as JPEG.
    pub version: Version,
    /// JPEG quality (1-100).
    pub quality: u8,
    /// Maximum long side in pixels (only for converted photos).
    pub max_side: Option<u32>,
    pub folders: Folders,
    /// .xmp file next to each photo with title, caption, location, favorite, albums.
    pub xmp: bool,
    /// File modification date = capture date.
    pub set_mtime: bool,
    /// Also export the Live Photo video.
    pub live_video: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: Format::Original,
            version: Version::Original,
            quality: 92,
            max_side: None,
            folders: Folders::Flat,
            xmp: false,
            set_mtime: true,
            live_video: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ExportProgress {
    pub total: usize,
    pub done: usize,
    /// Preparation phase (choosing the names, reading the catalog for each
    /// item): `done` counts the prepared items. Then it goes back to false
    /// and `done` counts the written ones.
    pub preparing: bool,
    pub current: String,
    /// The first errors (at most 500): only in the final report, not in the
    /// updates during the export.
    pub errors: Vec<String>,
    /// Total failed items (including beyond those in `errors`).
    pub failed: usize,
    pub cancelled: bool,
}

/// At most one progress update every so often (plus the first and the
/// last), as in the library verification.
const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

/// Sends the progress without the list of errors (it comes with the final
/// report): small events even with many errors.
fn report_light(p: &mut ExportProgress, on_progress: &mut (dyn FnMut(&ExportProgress) + Send)) {
    let errors = std::mem::take(&mut p.errors);
    on_progress(p);
    p.errors = errors;
}

/// Export progress callback (called from several threads, one at a time).
pub type OnExportProgress<'a> = &'a mut (dyn FnMut(&ExportProgress) + Send);

/// Exports the items in parallel: an error does not stop the others. First
/// the names of all files are chosen (and reserved), one at a time and in
/// item order, so the result does not depend on the threads; then writing
/// happens in parallel. No existing file is ever overwritten.
pub fn export(
    lib: &Library,
    ids: &[i64],
    dest: &Path,
    opts: &ExportOptions,
    cancel: &AtomicBool,
    on_progress: OnExportProgress,
) -> Result<ExportProgress> {
    use rayon::prelude::*;
    std::fs::create_dir_all(dest)?;
    let mut p = ExportProgress {
        total: ids.len(),
        preparing: true,
        ..Default::default()
    };
    on_progress(&p);
    let reserved = Mutex::new(Names::default());
    let error = |p: &mut ExportProgress, id: i64, err: anyhow::Error| {
        p.failed += 1;
        if p.errors.len() < 500 {
            let name = lib
                .asset(id)
                .map(|a| a.filename)
                .unwrap_or_else(|_| format!("#{id}"));
            p.errors.push(format!("{name}: {err:#}"));
        }
    };
    // Names, in order (with progress: on large libraries it takes a while).
    let mut plans = Vec::with_capacity(ids.len());
    let mut failed = 0;
    let mut last = std::time::Instant::now();
    for (n, &id) in ids.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            plan_one(lib, id, dest, opts, &reserved)
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!(tr!(InternalError))));
        match r {
            Ok(plan) => plans.push(plan),
            Err(err) => {
                error(&mut p, id, err);
                failed += 1;
            }
        }
        if last.elapsed() >= PROGRESS_EVERY {
            last = std::time::Instant::now();
            p.done = n + 1;
            report_light(&mut p, on_progress);
        }
    }
    // Writing: `done` restarts from the items that already failed.
    p.preparing = false;
    p.done = failed;
    report_light(&mut p, on_progress);
    let state = Mutex::new((p, on_progress, std::time::Instant::now()));
    // Few threads: originals are disk work, conversions each keep a whole
    // photo in memory.
    let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(1, 4));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("export-{i}"))
        .build()?;
    pool.install(|| {
        plans.par_iter().for_each(|plan| {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_one(lib, plan, opts)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!(tr!(InternalError))));
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            let (p, report, last) = &mut *g;
            match res {
                Ok(()) => p.current = plan.a.filename.clone(),
                Err(err) => error(p, plan.a.id, err),
            }
            p.done += 1;
            if last.elapsed() >= PROGRESS_EVERY || p.done == p.total {
                *last = std::time::Instant::now();
                report_light(p, &mut **report);
            }
        })
    });
    let (mut p, _, _) = state.into_inner().unwrap_or_else(|e| e.into_inner());
    p.cancelled = cancel.load(Ordering::Relaxed) && p.done < p.total;
    Ok(p)
}

/// Options for exporting the whole library: bit-for-bit identical
/// originals, year/month folders, XMP with the catalog metadata, file dates,
/// Live Photo videos.
pub fn library_options() -> ExportOptions {
    ExportOptions {
        format: Format::Original,
        version: Version::Both,
        folders: Folders::Date,
        xmp: true,
        set_mtime: true,
        live_video: true,
        ..Default::default()
    }
}

/// Exports the whole library (except the trash; hidden items included).
/// Existing names are not overwritten ("name (1).jpg"); an error on one item
/// does not stop the others. `edited_copy`: the edited versions too, next to
/// the originals.
pub fn export_library(
    lib: &Library,
    dest: &Path,
    edited_copy: bool,
    cancel: &AtomicBool,
    on_progress: OnExportProgress,
) -> Result<ExportProgress> {
    let ids = lib.reader().library_ids()?;
    export(
        lib,
        &ids,
        dest,
        &ExportOptions {
            version: if edited_copy {
                Version::Both
            } else {
                Version::Original
            },
            ..library_options()
        },
        cancel,
        on_progress,
    )
}

/// Maximum bytes of a name cleaned by [`safe`]: leaves room for the `(n)`
/// index, the edited-version suffix and the extension within the 255 bytes
/// of the most common file systems.
const SAFE_NAME_MAX: usize = 200;

/// Safe name for a file or folder (no separators or ".."), valid on Windows
/// too: no trailing spaces and dots, never a reserved name (`CON`, `NUL`,
/// `COM1`, …, with or without extension: it becomes `_CON`), at most
/// [`SAFE_NAME_MAX`] bytes (cut between one character and the next).
fn safe(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_control() || r#"/\:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trim = |s: &str| {
        s.trim_matches(|c: char| c.is_whitespace() || c == '.')
            .to_string()
    };
    let mut s = trim(&s);
    if s.len() > SAFE_NAME_MAX {
        let mut end = SAFE_NAME_MAX;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s = trim(&s);
    }
    if s.is_empty() {
        tr!(PhotoFallbackName).into()
    } else if windows_reserved(&s) {
        format!("_{s}")
    } else {
        s
    }
}

/// Windows reserved name (devices): `CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`…`COM9`, `LPT1`…`LPT9` (also with ¹²³), case-insensitive, alone or
/// followed by an extension.
fn windows_reserved(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or("").trim_end();
    let upper = base.to_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let mut chars = upper.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let rest: Vec<char> = chars.collect();
    (prefix == "COM" || prefix == "LPT")
        && rest.len() == 1
        && matches!(rest[0], '0'..='9' | '¹' | '²' | '³')
}

fn folder_for(lib: &Library, a: &AssetDetail, dest: &Path, f: Folders) -> Result<PathBuf> {
    Ok(match f {
        Folders::Flat => dest.to_path_buf(),
        Folders::Date => {
            let d = chrono::DateTime::from_timestamp(a.taken_at, 0).unwrap_or_default();
            dest.join(d.format("%Y").to_string())
                .join(d.format("%m").to_string())
        }
        Folders::Album => {
            let albums = lib.reader().albums_of(a.id)?;
            dest.join(
                albums
                    .first()
                    .map(|n| safe(n))
                    .unwrap_or_else(|| tr!(NoAlbumFolder).into()),
            )
        }
    })
}

/// Names reserved by an export (see [`free_base`]).
#[derive(Default)]
struct Names {
    /// Reserved paths, lowercased.
    taken: HashSet<PathBuf>,
    /// Per folder and base name (lowercased): `(n)` indexes already chosen.
    /// `prefix`: all those below it are chosen (the search restarts from
    /// there); the others chosen past a gap are in `above`.
    chosen: HashMap<PathBuf, (usize, HashSet<usize>)>,
}

/// First free name `stem`, `stem (1)`, … for all the given files (suffixes
/// to append to the name, e.g. ".jpg", " (edited).jpg") and the XMP
/// sidecar, neither on disk nor reserved for another item. The chosen names
/// stay reserved, case-insensitively on every system: "IMG.jpg" and
/// "img.jpg" are the same file on macOS and Windows, and a destination may
/// be a disk from another system. Indexes already chosen for the same name
/// in the same folder are not retried (their XMP is reserved): with
/// thousands of files with the same name the choice stays linear.
fn free_base(dir: &Path, stem: &str, suffixes: &[String], reserved: &Mutex<Names>) -> String {
    let key = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let mut names = reserved.lock().unwrap_or_else(|e| e.into_inner());
    let Names { taken, chosen } = &mut *names;
    let slot = chosen.entry(key(&dir.join(stem))).or_default();
    let mut i = slot.0;
    loop {
        if slot.1.contains(&i) {
            i += 1;
            continue;
        }
        let b = if i == 0 {
            stem.to_string()
        } else {
            format!("{stem} ({i})")
        };
        let paths: Vec<PathBuf> = suffixes
            .iter()
            .map(String::as_str)
            .chain([".xmp"])
            .map(|s| dir.join(format!("{b}{s}")))
            .collect();
        if paths
            .iter()
            .all(|p| !taken.contains(&key(p)) && !p.exists())
        {
            taken.extend(paths.iter().map(|p| key(p)));
            slot.1.insert(i);
            while slot.1.remove(&slot.0) {
                slot.0 += 1;
            }
            return b;
        }
        i += 1;
    }
}

/// Extension from a catalog value (which may be corrupted or tampered
/// with): only ASCII letters and digits, at most 10, lowercased; otherwise
/// `fallback`. Never separators or ".." in the name of an exported file.
pub(crate) fn safe_ext(ext: &str, fallback: &str) -> String {
    if is_clean_ext(ext) {
        ext.to_ascii_lowercase()
    } else {
        fallback.to_string()
    }
}

/// Valid extension in an exported name: only ASCII letters and digits, at
/// most 10.
fn is_clean_ext(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= 10 && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Base name and extension of an exported file from its original name.
/// The name's extension stays as is (uppercase too, `IMG_0001.JPG`) if it
/// is clean; otherwise the last part of the name stays in the base name and
/// the catalog extension is used, lowercased (see `safe_ext`).
fn export_stem_and_ext(name: &str, catalog_ext: &str) -> (String, String) {
    let p = Path::new(name);
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .filter(|e| is_clean_ext(e));
    match ext {
        Some(e) => {
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(tr!(PhotoFallbackName));
            (safe(stem), e.to_string())
        }
        None => (safe(name), safe_ext(catalog_ext, "bin")),
    }
}

/// Name suffix of the edited version: " (edited).<ext>".
fn edited_suffix(ext: &str) -> String {
    format!(" ({}).{ext}", tr!(EditedSuffix))
}

/// Edited version to export next to the original.
enum EditedOut {
    /// Ready-made render (Apple Photos): the file as is.
    Blob { hash: String, ext: String },
    /// Decoded and written in the output format, with the app's adjustments.
    Render,
}

/// The main file of an item.
enum MainOut {
    /// The original, bit-for-bit identical.
    Original,
    /// The render made in Apple Photos, as is.
    EditedBlob { hash: String },
    /// Decoded and written in the output format; `edited`: the edited
    /// version (Apple Photos render and app adjustments), else the original.
    Render { edited: bool },
}

/// What to write for an item, with the names already chosen.
struct Plan {
    a: AssetDetail,
    dir: PathBuf,
    base: String,
    out_ext: String,
    main: MainOut,
    adj: Option<Adjustments>,
    /// Live video with its extension (already cleaned).
    live: Option<(AssetDetail, String)>,
    edited: Option<EditedOut>,
}

/// Format of the decoded files: the chosen one, JPEG when "original" is
/// asked but there are edits to render.
fn render_format(o: &ExportOptions) -> Format {
    match o.format {
        Format::Original => Format::Jpeg,
        f => f,
    }
}

fn format_ext(f: Format) -> &'static str {
    match f {
        Format::Png => "png",
        _ => "jpg",
    }
}

/// First phase (sequential): folder and free names of an item.
fn plan_one(
    lib: &Library,
    id: i64,
    dest: &Path,
    o: &ExportOptions,
    reserved: &Mutex<Names>,
) -> Result<Plan> {
    let a = lib.asset(id)?;
    let dir = folder_for(lib, &a, dest, o.folders)?;
    let fallback = tr!(PhotoFallbackName);
    let name = Path::new(&a.filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(fallback);
    let (stem, orig_ext) = export_stem_and_ext(name, &a.ext);
    let adj = a.adjustments.as_deref().and_then(Adjustments::parse);
    let video = a.kind == "video";
    let apple = match (&a.edited_hash, &a.edited_ext) {
        (Some(h), Some(e)) => Some((h.clone(), safe_ext(e, "jpg"))),
        _ => None,
    };
    // Edits that can be applied: videos only have the Apple Photos render.
    let has_edits = (adj.is_some() && !video) || apple.is_some();
    let render_ext = format_ext(render_format(o));
    let (main, out_ext) = if o.version == Version::Edited && has_edits {
        match &apple {
            // An Apple Photos render is copied as is when no decoding is
            // needed: original format and no app adjustment on top.
            Some((h, e)) if video || (o.format == Format::Original && adj.is_none()) => {
                (MainOut::EditedBlob { hash: h.clone() }, e.clone())
            }
            _ => (MainOut::Render { edited: true }, render_ext.into()),
        }
    } else if video || o.format == Format::Original {
        (MainOut::Original, orig_ext.clone())
    } else {
        (MainOut::Render { edited: false }, render_ext.into())
    };
    let live = match (o.live_video, a.live_video_id) {
        (true, Some(v)) => {
            let v = lib.asset(v)?;
            let ext = safe_ext(&v.ext, "mov");
            Some((v, ext))
        }
        _ => None,
    };
    let edited = if o.version != Version::Both || !has_edits {
        None
    } else {
        match &apple {
            Some((h, e)) if video || (o.format == Format::Original && adj.is_none()) => {
                Some(EditedOut::Blob {
                    hash: h.clone(),
                    ext: e.clone(),
                })
            }
            _ => Some(EditedOut::Render),
        }
    };
    let mut suffixes = vec![format!(".{out_ext}")];
    if let Some((_, ext)) = &live {
        suffixes.push(format!(".{ext}"));
    }
    match &edited {
        Some(EditedOut::Render) => suffixes.push(edited_suffix(render_ext)),
        Some(EditedOut::Blob { ext, .. }) => suffixes.push(edited_suffix(ext)),
        None => {}
    }
    let base = free_base(&dir, &stem, &suffixes, reserved);
    Ok(Plan {
        a,
        dir,
        base,
        out_ext,
        main,
        adj,
        live,
        edited,
    })
}

/// Decodes an item: the edited version (Apple Photos render, then the app's
/// adjustments) or the untouched original; resized only for a converted
/// export.
fn render(
    lib: &Library,
    a: &AssetDetail,
    adj: Option<&Adjustments>,
    edited: bool,
    o: &ExportOptions,
) -> Result<DynamicImage> {
    let mut img = if edited {
        lib.full_image(a)?
    } else {
        lib.original_image(a)?
    };
    if let Some(adj) = adj.filter(|_| edited) {
        img = DynamicImage::ImageRgb8(edits::apply(&img, adj));
    }
    if o.format != Format::Original {
        if let Some(max) = o.max_side.filter(|&m| m > 0) {
            if img.width().max(img.height()) > max {
                img = img.resize(max, max, image::imageops::FilterType::Lanczos3);
            }
        }
    }
    Ok(img)
}

/// Second phase (parallel): writes the files of an item.
fn write_one(lib: &Library, plan: &Plan, o: &ExportOptions) -> Result<()> {
    let Plan {
        a,
        dir,
        base,
        out_ext,
        main,
        adj,
        live,
        edited,
    } = plan;
    std::fs::create_dir_all(dir)?;
    let target = dir.join(format!("{base}.{out_ext}"));
    let fmt = render_format(o);

    match main {
        MainOut::Original => lib.export_blob(a, &target)?,
        MainOut::EditedBlob { hash } => lib.export_hash(hash, &a.filename, &target)?,
        MainOut::Render { edited } => {
            let img = render(lib, a, adj.as_ref(), *edited, o)?;
            write_image(&img, &target, fmt, o.quality)?;
        }
    }
    let mut written = vec![target.clone()];
    if let Some((v, ext)) = live {
        let t = dir.join(format!("{base}.{ext}"));
        lib.export_blob(v, &t)?;
        written.push(t);
    }
    match edited {
        Some(EditedOut::Render) => {
            let t = dir.join(format!("{base}{}", edited_suffix(format_ext(fmt))));
            let img = render(lib, a, adj.as_ref(), true, o)?;
            write_image(&img, &t, fmt, o.quality)?;
            written.push(t);
        }
        Some(EditedOut::Blob { hash, ext }) => {
            let t = dir.join(format!("{base}{}", edited_suffix(ext)));
            lib.export_hash(hash, &a.filename, &t)?;
            written.push(t);
        }
        None => {}
    }
    if o.xmp {
        let albums = lib.reader().albums_of(a.id)?;
        let x = dir.join(format!("{base}.xmp"));
        // Never over an existing file.
        std::io::Write::write_all(
            &mut std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&x)?,
            xmp(a, &albums).as_bytes(),
        )?;
        written.push(x);
    }
    if o.set_mtime {
        let t = shot_time(a);
        for f in &written {
            if let Ok(file) = std::fs::File::options().write(true).open(f) {
                let _ = file.set_modified(t);
            }
        }
    }
    Ok(())
}

fn write_image(img: &DynamicImage, target: &Path, f: Format, quality: u8) -> Result<()> {
    let dir = target.parent().unwrap_or(Path::new("."));
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    {
        let mut w = std::io::BufWriter::new(tmp.as_file());
        if f == Format::Png {
            img.to_rgb8().write_to(&mut w, image::ImageFormat::Png)?;
        } else {
            let enc =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut w, quality.clamp(1, 100));
            img.to_rgb8().write_with_encoder(enc)?;
        }
        std::io::Write::flush(&mut w)?;
    }
    crate::store::persist_new(tmp, target)?;
    Ok(())
}

/// Capture instant: the catalog date is "naive" local time; with a known
/// time zone it is converted exactly, otherwise with this computer's zone.
fn shot_time(a: &AssetDetail) -> std::time::SystemTime {
    use chrono::TimeZone;
    let utc = match a.tz_offset {
        Some(off) => a.taken_at - off as i64,
        None => chrono::DateTime::from_timestamp(a.taken_at, 0)
            .and_then(|d| chrono::Local.from_local_datetime(&d.naive_utc()).earliest())
            .map(|d| d.timestamp())
            .unwrap_or(a.taken_at),
    };
    std::time::UNIX_EPOCH + std::time::Duration::from_secs(utc.max(0) as u64)
}

/// Text for XML: special characters as entities, control characters (not
/// allowed in XML 1.0, they make the file unreadable) removed; newlines and
/// tabs stay.
fn esc(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// GPS coordinate in XMP format: "45,27.852N".
fn xmp_coord(v: f64, pos: char, neg: char) -> String {
    let a = v.abs();
    let deg = a.trunc();
    format!(
        "{},{:.6}{}",
        deg as i64,
        (a - deg) * 60.0,
        if v >= 0.0 { pos } else { neg }
    )
}

/// XMP sidecar readable by Lightroom, darktable, digiKam and the like.
pub fn xmp(a: &AssetDetail, albums: &[String]) -> String {
    let date = chrono::DateTime::from_timestamp(a.taken_at, 0)
        .unwrap_or_default()
        .naive_utc();
    let mut date_s = date.format("%Y-%m-%dT%H:%M:%S").to_string();
    if let Some(off) = a.tz_offset {
        let sign = if off < 0 { '-' } else { '+' };
        let m = off.abs() / 60;
        date_s.push_str(&format!("{sign}{:02}:{:02}", m / 60, m % 60));
    }
    let mut props = vec![
        format!("   <exif:DateTimeOriginal>{date_s}</exif:DateTimeOriginal>"),
        format!("   <photoshop:DateCreated>{date_s}</photoshop:DateCreated>"),
    ];
    if a.favorite {
        props.push("   <xmp:Rating>5</xmp:Rating>".into());
    }
    if let (Some(lat), Some(lon)) = (a.lat, a.lon) {
        props.push(format!(
            "   <exif:GPSLatitude>{}</exif:GPSLatitude>",
            xmp_coord(lat, 'N', 'S')
        ));
        props.push(format!(
            "   <exif:GPSLongitude>{}</exif:GPSLongitude>",
            xmp_coord(lon, 'E', 'W')
        ));
    }
    let alt = |tag: &str, v: &str| {
        format!("   <{tag}>\n    <rdf:Alt>\n     <rdf:li xml:lang=\"x-default\">{}</rdf:li>\n    </rdf:Alt>\n   </{tag}>", esc(v))
    };
    if let Some(t) = &a.title {
        props.push(alt("dc:title", t));
    }
    if let Some(c) = &a.caption {
        props.push(alt("dc:description", c));
    }
    if !albums.is_empty() {
        let items: String = albums
            .iter()
            .map(|n| format!("     <rdf:li>{}</rdf:li>\n", esc(n)))
            .collect();
        props.push(format!(
            "   <dc:subject>\n    <rdf:Bag>\n{items}    </rdf:Bag>\n   </dc:subject>"
        ));
    }
    format!(
        "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n\
 <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n\
  <rdf:Description rdf:about=\"\"\n\
    xmlns:dc=\"http://purl.org/dc/elements/1.1/\"\n\
    xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"\n\
    xmlns:exif=\"http://ns.adobe.com/exif/1.0/\"\n\
    xmlns:photoshop=\"http://ns.adobe.com/photoshop/1.0/\">\n\
{}\n\
  </rdf:Description>\n\
 </rdf:RDF>\n\
</x:xmpmeta>\n\
<?xpacket end=\"w\"?>\n",
        props.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xmp_text_has_no_control_characters() {
        assert_eq!(
            esc("a\u{0}b\u{7}c\u{1b}d\ne\tf<&>\""),
            "abcd\ne\tf&lt;&amp;&gt;&quot;"
        );
    }

    #[test]
    fn reserved_names_are_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let r = Mutex::new(Names::default());
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        std::fs::write(dir.path().join("a.jpg"), b"x").unwrap();
        assert_eq!(free_base(dir.path(), "a", &s(&[".jpg"]), &r), "a (1)");
        // Reserved but not yet written: not reused.
        assert_eq!(free_base(dir.path(), "a", &s(&[".jpg"]), &r), "a (2)");
        // With another extension the base name is free; then it is reserved
        // (also through its XMP sidecar).
        assert_eq!(free_base(dir.path(), "a", &s(&[".mov"]), &r), "a");
        assert_eq!(free_base(dir.path(), "a", &s(&[".png"]), &r), "a (3)");
        assert_eq!(free_base(dir.path(), "b", &s(&[".jpg", ".mov"]), &r), "b");
        // The edited version's name counts too.
        std::fs::write(dir.path().join("c (edited).jpg"), b"x").unwrap();
        assert_eq!(
            free_base(dir.path(), "c", &s(&[".jpg", " (edited).jpg"]), &r),
            "c (1)"
        );
        // Upper and lower case: the same name, even on case-sensitive file systems.
        assert_eq!(free_base(dir.path(), "D", &s(&[".JPG"]), &r), "D");
        assert_eq!(free_base(dir.path(), "d", &s(&[".jpg"]), &r), "d (1)");
        // Many same-name files: each takes the next one, without retrying the others.
        for i in 0..2000 {
            let b = free_base(dir.path(), "e", &s(&[".jpg"]), &r);
            assert_eq!(
                b,
                if i == 0 {
                    "e".to_string()
                } else {
                    format!("e ({i})")
                }
            );
        }
        assert_eq!(
            r.lock().unwrap().chosen
                [&PathBuf::from(dir.path().join("e").to_string_lossy().to_lowercase())]
                .0,
            2000
        );
    }

    /// Extensions from the catalog (tampered with or corrupted): never paths.
    #[test]
    fn hostile_extensions_never_leave_the_folder() {
        for (bad, fb) in [
            ("../x", "bin"),
            ("..\\..\\x", "jpg"),
            ("", "mov"),
            ("a/b", "bin"),
            ("jpg\u{0}", "bin"),
            ("verylongext1", "bin"),
            ("é", "bin"),
        ] {
            assert_eq!(safe_ext(bad, fb), fb, "{bad:?}");
        }
        assert_eq!(safe_ext("JPG", "bin"), "jpg");
        assert_eq!(safe_ext("mp4", "bin"), "mp4");
    }

    #[test]
    fn original_extensions_keep_their_case_and_odd_ones_stay_in_the_name() {
        let f = export_stem_and_ext;
        assert_eq!(f("IMG_0001.JPG", "jpg"), ("IMG_0001".into(), "JPG".into()));
        assert_eq!(f("a.heic", "heic"), ("a".into(), "heic".into()));
        // Last part not clean: stays in the name, extension from the catalog.
        assert_eq!(f("photo.jp g", "JPG"), ("photo.jp g".into(), "jpg".into()));
        assert_eq!(f("noext", "PNG"), ("noext".into(), "png".into()));
        assert_eq!(
            f("x.verylongext1", "../x"),
            ("x.verylongext1".into(), "bin".into())
        );
    }

    #[test]
    fn names_are_valid_on_windows() {
        for (bad, want) in [
            ("CON", "_CON"),
            ("con", "_con"),
            ("Nul.txt", "_Nul.txt"),
            ("com1", "_com1"),
            ("LPT9.tar.gz", "_LPT9.tar.gz"),
            ("COM¹", "_COM¹"),
            ("aux ", "_aux"),
            ("Holiday. . ", "Holiday"),
            ("COM0", "_COM0"),
            ("lpt0", "_lpt0"),
            ("CONIN$", "_CONIN$"),
            ("conout$.log", "_conout$.log"),
            ("COM10", "COM10"),
            ("CONSOLE", "CONSOLE"),
            ("console.log", "console.log"),
        ] {
            assert_eq!(safe(bad), want, "{bad:?}");
        }
        // Long: cut between one character and the next, never past the maximum.
        let long = "è".repeat(300);
        let s = safe(&long);
        assert!(s.len() <= SAFE_NAME_MAX && s.len() >= SAFE_NAME_MAX - 1);
        assert!(s.chars().all(|c| c == 'è'));
        let s = safe(&format!("{}.   x", "a".repeat(SAFE_NAME_MAX - 2)));
        assert!(!s.ends_with(['.', ' ']), "{s:?}");
    }

    #[test]
    fn fallback_names_follow_the_language() {
        assert_eq!(safe("  ..  "), tr!(PhotoFallbackName));
        assert_eq!(
            edited_suffix("jpg"),
            format!(" ({}).jpg", tr!(EditedSuffix))
        );
        assert_eq!(
            crate::i18n::tr_in(crate::i18n::Key::EditedSuffix, crate::i18n::Lang::It),
            "modificata"
        );
    }
}
