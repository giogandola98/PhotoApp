//! Export configurabile: originali identici o foto convertite (JPEG/PNG, con
//! le modifiche), sottocartelle per data o album, file XMP con i metadati che
//! vivono solo nel catalogo, data del file uguale alla data di scatto.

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
    /// Accanto all'originale anche la versione modificata (quella fatta in
    /// Apple Foto o le regolazioni dell'app applicate), come
    /// "<nome> (modificata).<ext>" nella lingua dell'app.
    pub edited_copy: bool,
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
            edited_copy: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ExportProgress {
    pub total: usize,
    pub done: usize,
    /// Fase di preparazione (scelta dei nomi, con la lettura del catalogo per
    /// ogni elemento): `done` conta gli elementi preparati. Poi torna falso e
    /// `done` conta quelli scritti.
    pub preparing: bool,
    pub current: String,
    /// I primi errori (al massimo 500): solo nel resoconto finale, non negli
    /// aggiornamenti durante l'export.
    pub errors: Vec<String>,
    /// Elementi non riusciti in tutto (anche oltre quelli in `errors`).
    pub failed: usize,
    pub cancelled: bool,
}

/// Al massimo un aggiornamento dell'avanzamento ogni tanto (più il primo e
/// l'ultimo), come nella verifica della libreria.
const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

/// Manda l'avanzamento senza l'elenco degli errori (arriva con il resoconto
/// finale): eventi piccoli anche con molti errori.
fn report_light(p: &mut ExportProgress, on_progress: &mut (dyn FnMut(&ExportProgress) + Send)) {
    let errors = std::mem::take(&mut p.errors);
    on_progress(p);
    p.errors = errors;
}

/// Funzione di avanzamento dell'export (chiamata da più thread, una alla volta).
pub type OnExportProgress<'a> = &'a mut (dyn FnMut(&ExportProgress) + Send);

/// Esporta gli elementi in parallelo: un errore non ferma gli altri. Prima
/// si scelgono (e prenotano) i nomi di tutti i file, uno alla volta e
/// nell'ordine degli elementi, così l'esito non dipende dai thread; poi si
/// scrive in parallelo. Nessun file esistente viene mai sovrascritto.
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
    // Nomi, in ordine (con l'avanzamento: su librerie grandi dura).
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
    // Scrittura: `done` riparte dagli elementi già non riusciti.
    p.preparing = false;
    p.done = failed;
    report_light(&mut p, on_progress);
    let state = Mutex::new((p, on_progress, std::time::Instant::now()));
    // Pochi thread: gli originali sono lavoro su disco, le conversioni
    // tengono in memoria una foto intera ciascuna.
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
        edited_copy: true,
        ..Default::default()
    }
}

/// Esporta tutta la libreria (tranne il cestino; nascosti compresi). I nomi
/// già presenti non vengono sovrascritti ("nome (1).jpg"); un errore su un
/// elemento non ferma gli altri. `edited_copy`: anche le versioni modificate,
/// accanto agli originali.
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
            edited_copy,
            ..library_options()
        },
        cancel,
        on_progress,
    )
}

/// Byte massimi di un nome ripulito da [`safe`]: resta spazio per indice
/// `(n)`, suffisso della versione modificata ed estensione entro i 255 byte
/// dei file system più comuni.
const SAFE_NAME_MAX: usize = 200;

/// Nome sicuro per un file o una cartella (niente separatori o ".."), valido
/// anche su Windows: senza spazi e punti in fondo, mai un nome riservato
/// (`CON`, `NUL`, `COM1`, …, con o senza estensione: diventa `_CON`), al
/// massimo [`SAFE_NAME_MAX`] byte (tagliato tra un carattere e l'altro).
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

/// Nome riservato di Windows (dispositivi): `CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`…`COM9`, `LPT1`…`LPT9` (anche con ¹²³), senza distinguere
/// maiuscole e minuscole, da soli o seguiti da un'estensione.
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

/// Nomi prenotati da un export (vedi [`free_base`]).
#[derive(Default)]
struct Names {
    /// Percorsi prenotati, in minuscolo.
    taken: HashSet<PathBuf>,
    /// Per cartella e nome di base (in minuscolo): indici `(n)` già scelti.
    /// `prefix`: tutti quelli sotto sono scelti (si riparte da lì); gli altri
    /// scelti oltre un buco sono in `above`.
    chosen: HashMap<PathBuf, (usize, HashSet<usize>)>,
}

/// Primo nome libero `stem`, `stem (1)`, … per tutti i file indicati
/// (suffissi da aggiungere al nome, es. ".jpg", " (modificata).jpg") e il
/// sidecar XMP, né su disco né prenotato per un altro elemento. I nomi
/// scelti restano prenotati, senza distinguere maiuscole e minuscole su
/// tutti i sistemi: "IMG.jpg" e "img.jpg" sono lo stesso file su macOS e
/// Windows, e una destinazione può essere un disco di un altro sistema.
/// Gli indici già scelti per lo stesso nome nella stessa cartella non si
/// riprovano (il loro XMP è prenotato): con migliaia di file omonimi la
/// scelta resta lineare.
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

/// Estensione da un valore del catalogo (che può essere rovinato o
/// manomesso): solo lettere e cifre ASCII, al massimo 10, in minuscolo;
/// altrimenti `fallback`. Mai separatori o ".." nel nome di un file esportato.
pub(crate) fn safe_ext(ext: &str, fallback: &str) -> String {
    if is_clean_ext(ext) {
        ext.to_ascii_lowercase()
    } else {
        fallback.to_string()
    }
}

/// Estensione valida in un nome esportato: solo lettere e cifre ASCII, al
/// massimo 10.
fn is_clean_ext(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= 10 && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Nome di base ed estensione di un file esportato dal suo nome originale.
/// L'estensione del nome resta com'è (anche in maiuscolo, `IMG_0001.JPG`)
/// se è pulita; altrimenti l'ultima parte del nome resta nel nome di base e
/// si usa l'estensione del catalogo, in minuscolo (vedi `safe_ext`).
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

/// Suffisso del nome della versione modificata: " (modificata).<ext>".
fn edited_suffix(ext: &str) -> String {
    format!(" ({}).{ext}", tr!(EditedSuffix))
}

/// Versione modificata da esportare accanto all'originale.
enum EditedOut {
    /// Render già pronta (Apple Foto): il file così com'è.
    Blob { hash: String, ext: String },
    /// Regolazioni dell'app da applicare: JPEG.
    Render,
}

/// Cosa scrivere per un elemento, con i nomi già scelti.
struct Plan {
    a: AssetDetail,
    dir: PathBuf,
    base: String,
    out_ext: String,
    convert: bool,
    adj: Option<Adjustments>,
    /// Video Live con la sua estensione (già ripulita).
    live: Option<(AssetDetail, String)>,
    edited: Option<EditedOut>,
}

/// Prima fase (in sequenza): cartella e nomi liberi di un elemento.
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
    // Si converte solo se richiesto (formato) o se ci sono modifiche da applicare.
    let convert = !video && (o.format != Format::Original || (o.apply_edits && adj.is_some()));
    let out_ext = match (convert, o.format) {
        (false, _) => orig_ext.clone(),
        (true, Format::Png) => "png".into(),
        (true, _) => "jpg".into(),
    };
    let live = match (o.live_video, a.live_video_id) {
        (true, Some(v)) => {
            let v = lib.asset(v)?;
            let ext = safe_ext(&v.ext, "mov");
            Some((v, ext))
        }
        _ => None,
    };
    // La versione modificata a parte serve solo se il file principale è
    // l'originale (convertendo con le modifiche sono già dentro).
    let edited = if !o.edited_copy || convert {
        None
    } else if adj.is_some() && !video {
        Some(EditedOut::Render)
    } else {
        match (&a.edited_hash, &a.edited_ext) {
            (Some(h), Some(e)) => Some(EditedOut::Blob {
                hash: h.clone(),
                ext: safe_ext(e, "jpg"),
            }),
            _ => None,
        }
    };
    let mut suffixes = vec![format!(".{out_ext}")];
    if let Some((_, ext)) = &live {
        suffixes.push(format!(".{ext}"));
    }
    match &edited {
        Some(EditedOut::Render) => suffixes.push(edited_suffix("jpg")),
        Some(EditedOut::Blob { ext, .. }) => suffixes.push(edited_suffix(ext)),
        None => {}
    }
    let base = free_base(&dir, &stem, &suffixes, reserved);
    Ok(Plan {
        a,
        dir,
        base,
        out_ext,
        convert,
        adj,
        live,
        edited,
    })
}

/// Seconda fase (in parallelo): scrive i file di un elemento.
fn write_one(lib: &Library, plan: &Plan, o: &ExportOptions) -> Result<()> {
    let Plan {
        a,
        dir,
        base,
        out_ext,
        convert,
        adj,
        live,
        edited,
    } = plan;
    std::fs::create_dir_all(dir)?;
    let target = dir.join(format!("{base}.{out_ext}"));

    if *convert {
        let mut img = lib.full_image(a)?;
        if let Some(adj) = adj
            .as_ref()
            .filter(|_| o.apply_edits || o.format != Format::Original)
        {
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
    if let Some((v, ext)) = live {
        let t = dir.join(format!("{base}.{ext}"));
        lib.export_blob(v, &t)?;
        written.push(t);
    }
    match edited {
        Some(EditedOut::Render) => {
            let t = dir.join(format!("{base}{}", edited_suffix("jpg")));
            let mut img = lib.full_image(a)?;
            if let Some(adj) = adj {
                img = DynamicImage::ImageRgb8(edits::apply(&img, adj));
            }
            write_image(&img, &t, Format::Jpeg, o.quality)?;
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
        // Mai sopra un file esistente.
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
    format!(
        "{},{:.6}{}",
        deg as i64,
        (a - deg) * 60.0,
        if v >= 0.0 { pos } else { neg }
    )
}

/// Sidecar XMP leggibile da Lightroom, darktable, digiKam e simili.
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
        // Prenotato ma non ancora scritto: non si riusa.
        assert_eq!(free_base(dir.path(), "a", &s(&[".jpg"]), &r), "a (2)");
        // Con un'altra estensione il nome di base è libero; poi è prenotato
        // (anche tramite il suo sidecar XMP).
        assert_eq!(free_base(dir.path(), "a", &s(&[".mov"]), &r), "a");
        assert_eq!(free_base(dir.path(), "a", &s(&[".png"]), &r), "a (3)");
        assert_eq!(free_base(dir.path(), "b", &s(&[".jpg", ".mov"]), &r), "b");
        // Anche il nome della versione modificata conta.
        std::fs::write(dir.path().join("c (edited).jpg"), b"x").unwrap();
        assert_eq!(
            free_base(dir.path(), "c", &s(&[".jpg", " (edited).jpg"]), &r),
            "c (1)"
        );
        // Maiuscole e minuscole: lo stesso nome, anche su file system che le distinguono.
        assert_eq!(free_base(dir.path(), "D", &s(&[".JPG"]), &r), "D");
        assert_eq!(free_base(dir.path(), "d", &s(&[".jpg"]), &r), "d (1)");
        // Molti omonimi: ognuno prende il successivo, senza riprovare gli altri.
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

    /// Estensioni dal catalogo (manomesso o rovinato): mai percorsi.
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
        // Ultima parte non pulita: resta nel nome, estensione dal catalogo.
        assert_eq!(f("foto.jp g", "JPG"), ("foto.jp g".into(), "jpg".into()));
        assert_eq!(f("senza", "PNG"), ("senza".into(), "png".into()));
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
            ("Vacanze. . ", "Vacanze"),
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
        // Lungo: tagliato tra un carattere e l'altro, mai oltre il massimo.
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
