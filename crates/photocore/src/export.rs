//! Export configurabile: originali identici o foto convertite (JPEG/PNG, con
//! le modifiche), sottocartelle per data o album, file XMP con i metadati che
//! vivono solo nel catalogo, data del file uguale alla data di scatto.

use crate::tr;
use crate::db::AssetDetail;
use crate::edits::{self, Adjustments};
use crate::library::Library;
use anyhow::Result;
use image::DynamicImage;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    /// Il file originale, identico bit per bit (verificato).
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
    /// AAAA/MM
    Date,
    /// Una cartella per album (il primo in ordine alfabetico), "Senza album" per gli altri.
    Album,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ExportOptions {
    pub format: Format,
    /// Con `Original`: le foto modificate escono come JPEG con le modifiche.
    pub apply_edits: bool,
    /// Qualità JPEG (1-100).
    pub quality: u8,
    /// Lato lungo massimo in pixel (solo per le foto convertite).
    pub max_side: Option<u32>,
    pub folders: Folders,
    /// File .xmp accanto a ogni foto con titolo, didascalia, posizione, preferito, album.
    pub xmp: bool,
    /// Data di modifica del file = data di scatto.
    pub set_mtime: bool,
    /// Esporta anche il video delle Live Photo.
    pub live_video: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: Format::Original,
            apply_edits: false,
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
    pub current: String,
    pub errors: Vec<String>,
    pub cancelled: bool,
}

/// Funzione di avanzamento dell'export (chiamata da più thread, una alla volta).
pub type OnExportProgress<'a> = &'a mut (dyn FnMut(&ExportProgress) + Send);

/// Esporta gli elementi in parallelo: un errore non ferma gli altri. I nomi
/// dei file si scelgono uno alla volta (prenotandoli), poi si scrive in
/// parallelo; nessun file esistente viene mai sovrascritto.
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
    let p = ExportProgress { total: ids.len(), ..Default::default() };
    on_progress(&p);
    let state = Mutex::new((p, on_progress));
    let reserved = Mutex::new(HashSet::new());
    // Pochi thread: gli originali sono lavoro su disco, le conversioni
    // tengono in memoria una foto intera ciascuna.
    let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(1, 4));
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|i| format!("export-{i}")).build()?;
    pool.install(|| {
        ids.par_iter().for_each(|&id| {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let a = lib.asset(id)?;
                export_one(lib, &a, dest, opts, &reserved).map(|()| a.filename)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!(tr!(InternalError))));
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            let (p, report) = &mut *g;
            match res {
                Ok(name) => p.current = name,
                Err(err) => {
                    if p.errors.len() < 500 {
                        let name = lib.asset(id).map(|a| a.filename).unwrap_or_else(|_| format!("#{id}"));
                        p.errors.push(format!("{name}: {err:#}"));
                    }
                }
            }
            p.done += 1;
            report(p);
        })
    });
    let (mut p, _) = state.into_inner().unwrap_or_else(|e| e.into_inner());
    p.cancelled = cancel.load(Ordering::Relaxed) && p.done < p.total;
    Ok(p)
}

/// Opzioni dell'export di tutta la libreria: originali identici bit per
/// bit, cartelle anno/mese, XMP con i metadati del catalogo, data dei file,
/// video delle Live Photo.
pub fn library_options() -> ExportOptions {
    ExportOptions {
        format: Format::Original,
        apply_edits: false,
        folders: Folders::Date,
        xmp: true,
        set_mtime: true,
        live_video: true,
        ..Default::default()
    }
}

/// Esporta tutta la libreria (tranne il cestino; nascosti compresi). I nomi
/// già presenti non vengono sovrascritti ("nome (1).jpg"); un errore su un
/// elemento non ferma gli altri.
pub fn export_library(
    lib: &Library,
    dest: &Path,
    cancel: &AtomicBool,
    on_progress: OnExportProgress,
) -> Result<ExportProgress> {
    let ids = lib.reader().library_ids()?;
    export(lib, &ids, dest, &library_options(), cancel, on_progress)
}

/// Nome sicuro per un file o una cartella (niente separatori o "..").
fn safe(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_control() || r#"/\:*?"<>|"#.contains(c) { '_' } else { c })
        .collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() { "foto".into() } else { s }
}

fn folder_for(lib: &Library, a: &AssetDetail, dest: &Path, f: Folders) -> Result<PathBuf> {
    Ok(match f {
        Folders::Flat => dest.to_path_buf(),
        Folders::Date => {
            let d = chrono::DateTime::from_timestamp(a.taken_at, 0).unwrap_or_default();
            dest.join(d.format("%Y").to_string()).join(d.format("%m").to_string())
        }
        Folders::Album => {
            let albums = lib.reader().albums_of(a.id)?;
            dest.join(albums.first().map(|n| safe(n)).unwrap_or_else(|| tr!(NoAlbumFolder).into()))
        }
    })
}

/// Primo nome libero `stem`, `stem (1)`, … per tutte le estensioni indicate
/// (e il sidecar XMP), né su disco né prenotato da un altro export in corso
/// in parallelo. I nomi scelti restano prenotati.
fn free_base(dir: &Path, stem: &str, exts: &[&str], reserved: &Mutex<HashSet<PathBuf>>) -> String {
    let mut taken = reserved.lock().unwrap_or_else(|e| e.into_inner());
    let mut i = 0;
    loop {
        let b = if i == 0 { stem.to_string() } else { format!("{stem} ({i})") };
        let paths: Vec<PathBuf> = exts.iter().chain(&["xmp"]).map(|e| dir.join(format!("{b}.{e}"))).collect();
        if paths.iter().all(|p| !taken.contains(p) && !p.exists()) {
            taken.extend(paths);
            return b;
        }
        i += 1;
    }
}

fn export_one(lib: &Library, a: &AssetDetail, dest: &Path, o: &ExportOptions, reserved: &Mutex<HashSet<PathBuf>>) -> Result<()> {
    let dir = folder_for(lib, a, dest, o.folders)?;
    std::fs::create_dir_all(&dir)?;
    let name = Path::new(&a.filename).file_name().and_then(|s| s.to_str()).unwrap_or("foto");
    let stem = safe(Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("foto"));
    let orig_ext = Path::new(name).extension().and_then(|s| s.to_str()).unwrap_or(&a.ext).to_string();
    let adj = a.adjustments.as_deref().and_then(Adjustments::parse);
    let video = a.kind == "video";
    // Si converte solo se richiesto (formato) o se ci sono modifiche da applicare.
    let convert = !video && (o.format != Format::Original || (o.apply_edits && adj.is_some()));
    let out_ext = match (convert, o.format) {
        (false, _) => orig_ext.as_str(),
        (true, Format::Png) => "png",
        (true, _) => "jpg",
    };
    let live = match (o.live_video, a.live_video_id) {
        (true, Some(v)) => Some(lib.asset(v)?),
        _ => None,
    };
    let live_ext = live.as_ref().map(|v| v.ext.clone());
    let mut exts = vec![out_ext];
    if let Some(e) = &live_ext {
        exts.push(e);
    }
    let base = free_base(&dir, &stem, &exts, reserved);
    let target = dir.join(format!("{base}.{out_ext}"));

    if convert {
        let mut img = lib.full_image(a)?;
        if let Some(adj) = adj.as_ref().filter(|_| o.apply_edits || o.format != Format::Original) {
            img = DynamicImage::ImageRgb8(edits::apply(&img, adj));
        }
        if let Some(max) = o.max_side.filter(|&m| m > 0) {
            if img.width().max(img.height()) > max {
                img = img.resize(max, max, image::imageops::FilterType::Lanczos3);
            }
        }
        write_image(&img, &target, o.format, o.quality)?;
    } else {
        lib.export_blob(a, &target)?;
    }
    let mut written = vec![target.clone()];
    if let (Some(v), Some(e)) = (&live, &live_ext) {
        let t = dir.join(format!("{base}.{e}"));
        lib.export_blob(v, &t)?;
        written.push(t);
    }
    if o.xmp {
        let albums = lib.reader().albums_of(a.id)?;
        let x = dir.join(format!("{base}.xmp"));
        // Mai sopra un file esistente.
        std::io::Write::write_all(&mut std::fs::OpenOptions::new().write(true).create_new(true).open(&x)?, xmp(a, &albums).as_bytes())?;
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
            let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut w, quality.clamp(1, 100));
            img.to_rgb8().write_with_encoder(enc)?;
        }
        std::io::Write::flush(&mut w)?;
    }
    crate::store::persist_new(tmp, target)?;
    Ok(())
}

/// Istante dello scatto: la data del catalogo è ora locale "ingenua"; con il
/// fuso noto si converte esattamente, altrimenti col fuso di questo computer.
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

/// Testo per l'XML: caratteri speciali come entità, caratteri di controllo
/// (non ammessi in XML 1.0, rendono il file illeggibile) tolti; restano a
/// capo e tabulazioni.
fn esc(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}


/// Coordinata GPS in formato XMP: "45,27.852N".
fn xmp_coord(v: f64, pos: char, neg: char) -> String {
    let a = v.abs();
    let deg = a.trunc();
    format!("{},{:.6}{}", deg as i64, (a - deg) * 60.0, if v >= 0.0 { pos } else { neg })
}

/// Sidecar XMP leggibile da Lightroom, darktable, digiKam e simili.
pub fn xmp(a: &AssetDetail, albums: &[String]) -> String {
    let date = chrono::DateTime::from_timestamp(a.taken_at, 0).unwrap_or_default().naive_utc();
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
        props.push(format!("   <exif:GPSLatitude>{}</exif:GPSLatitude>", xmp_coord(lat, 'N', 'S')));
        props.push(format!("   <exif:GPSLongitude>{}</exif:GPSLongitude>", xmp_coord(lon, 'E', 'W')));
    }
    let alt = |tag: &str, v: &str| format!("   <{tag}>\n    <rdf:Alt>\n     <rdf:li xml:lang=\"x-default\">{}</rdf:li>\n    </rdf:Alt>\n   </{tag}>", esc(v));
    if let Some(t) = &a.title {
        props.push(alt("dc:title", t));
    }
    if let Some(c) = &a.caption {
        props.push(alt("dc:description", c));
    }
    if !albums.is_empty() {
        let items: String = albums.iter().map(|n| format!("     <rdf:li>{}</rdf:li>\n", esc(n))).collect();
        props.push(format!("   <dc:subject>\n    <rdf:Bag>\n{items}    </rdf:Bag>\n   </dc:subject>"));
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
        assert_eq!(esc("a\u{0}b\u{7}c\u{1b}d\ne\tf<&>\""), "abcd\ne\tf&lt;&amp;&gt;&quot;");
    }

    #[test]
    fn reserved_names_are_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let r = Mutex::new(HashSet::new());
        std::fs::write(dir.path().join("a.jpg"), b"x").unwrap();
        assert_eq!(free_base(dir.path(), "a", &["jpg"], &r), "a (1)");
        // Prenotato ma non ancora scritto: non si riusa.
        assert_eq!(free_base(dir.path(), "a", &["jpg"], &r), "a (2)");
        // Con un'altra estensione il nome di base è libero; poi è prenotato
        // (anche tramite il suo sidecar XMP).
        assert_eq!(free_base(dir.path(), "a", &["mov"], &r), "a");
        assert_eq!(free_base(dir.path(), "a", &["png"], &r), "a (3)");
        assert_eq!(free_base(dir.path(), "b", &["jpg", "mov"], &r), "b");
    }
}
