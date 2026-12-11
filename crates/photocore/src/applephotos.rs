//! Import da una libreria Apple Foto (`*.photoslibrary`, macOS 10.15+).
//!
//! Legge `database/Photos.sqlite` in sola lettura e non modifica mai la libreria.
//! Importa: originali (anche HEIC), video, Live Photo (clip `_3.mov` collegata),
//! RAW+JPEG, versioni modificate (`resources/renders`), preferiti, nascosti,
//! titoli/didascalie, GPS, data con fuso, album e cartelle.
//!
//! Nota: con "Ottimizza spazio su Mac" (iCloud) alcuni originali non sono sul
//! disco. Vengono contati come mancanti e segnalati.

use crate::import::{import_items, ImportItem, ImportOptions, Progress};
use crate::library::Library;
use crate::meta;
use crate::tr;
use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Secondi tra l'epoca Unix e l'epoca Apple (2001-01-01).
const APPLE_EPOCH: i64 = 978_307_200;
const SOURCE: &str = "applephotos";

#[derive(Debug, Clone, Default, Serialize)]
pub struct AppleImportReport {
    pub progress: Progress,
    pub missing_originals: usize,
    pub albums: usize,
    pub live_photos: usize,
    pub edited: usize,
    pub missing_examples: Vec<String>,
    /// File in `originals/` che non corrispondono a nessun elemento di Foto
    /// (percorsi relativi alla libreria di Foto): non importati, mai ignorati
    /// in silenzio.
    pub unmatched: Vec<String>,
}

struct PAsset {
    pk: i64,
    uuid: String,
    directory: String,
    filename: String,
    original_filename: Option<String>,
    date: Option<f64>,
    tz_offset: Option<i32>,
    lat: Option<f64>,
    lon: Option<f64>,
    favorite: bool,
    hidden: bool,
    has_adjustments: bool,
    title: Option<String>,
    caption: Option<String>,
    screenshot: bool,
}

/// Apre il catalogo di Apple Foto in sola lettura. Se non si riesce (Foto
/// aperto, volume non scrivibile) lavora su una copia del database con il suo
/// journal WAL, così le modifiche recenti non vanno perse. Su APFS la copia è
/// un clone e non occupa spazio. La cartella temporanea va tenuta in vita.
fn open_ro(path: &Path) -> Result<(Connection, Option<tempfile::TempDir>)> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let ok = |c: &Connection| {
        c.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        })
        .is_ok()
    };
    if let Ok(c) = Connection::open_with_flags(path, flags) {
        if ok(&c) {
            return Ok((c, None));
        }
    }
    let dir = tempfile::tempdir()?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!(tr!(InvalidPath)))?;
    for suffix in ["", "-wal", "-shm"] {
        let mut src = path.as_os_str().to_owned();
        src.push(suffix);
        let src = PathBuf::from(src);
        if src.exists() {
            let mut dst = name.to_owned();
            dst.push(suffix);
            std::fs::copy(&src, dir.path().join(dst))?;
        }
    }
    let c = Connection::open(dir.path().join(name))?;
    if !ok(&c) {
        anyhow::bail!(tr!(CannotRead, path = path.display()));
    }
    Ok((c, Some(dir)))
}

/// Nome di tabella/colonna letto dal database esterno, racchiuso tra
/// virgolette per l'uso in SQL.
fn q(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn has_table(c: &Connection, name: &str) -> bool {
    c.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
        [name],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn columns(c: &Connection, table: &str) -> Vec<String> {
    let Ok(mut st) = c.prepare(&format!("PRAGMA table_info({})", q(table))) else {
        return vec![];
    };
    st.query_map([], |r| r.get::<_, String>(1))
        .map(|it| it.filter_map(|x| x.ok()).collect())
        .unwrap_or_default()
}

/// Trova la tabella ponte album↔foto, il cui nome cambia tra versioni di macOS
/// (es. `Z_26ASSETS`, `Z_28ASSETS`, `Z_30ASSETS`).
fn album_join_table(c: &Connection) -> Option<(String, String, String, Option<String>)> {
    let mut st = c
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Z\\_%ASSETS' ESCAPE '\\'")
        .ok()?;
    let names: Vec<String> = st
        .query_map([], |r| r.get(0))
        .ok()?
        .filter_map(|x| x.ok())
        .collect();
    for t in names {
        let cols = columns(c, &t);
        let album = cols
            .iter()
            .find(|c| c.starts_with("Z_") && c.ends_with("ALBUMS"));
        let asset = cols
            .iter()
            .find(|c| c.starts_with("Z_") && c.ends_with("ASSETS") && !c.starts_with("Z_FOK"));
        let order = cols.iter().find(|c| c.starts_with("Z_FOK_"));
        if let (Some(a), Some(s)) = (album, asset) {
            return Some((t.clone(), a.clone(), s.clone(), order.cloned()));
        }
    }
    None
}

fn read_assets(c: &Connection) -> Result<Vec<PAsset>> {
    let asset_table = if has_table(c, "ZASSET") {
        "ZASSET"
    } else if has_table(c, "ZGENERICASSET") {
        "ZGENERICASSET"
    } else {
        bail!(tr!(ApplePhotosSchema))
    };
    let acols = columns(c, asset_table);
    let has = |n: &str| acols.iter().any(|c| c == n);
    let attr_cols = columns(c, "ZADDITIONALASSETATTRIBUTES");
    let attr_has = |n: &str| attr_cols.iter().any(|c| c == n);
    let has_desc = has_table(c, "ZASSETDESCRIPTION");

    let tz = if attr_has("ZTIMEZONEOFFSET") {
        "aa.ZTIMEZONEOFFSET"
    } else {
        "NULL"
    };
    let title = if attr_has("ZTITLE") {
        "aa.ZTITLE"
    } else if has("ZTITLE") {
        "a.ZTITLE"
    } else {
        "NULL"
    };
    let caption = if has_desc && attr_has("ZASSETDESCRIPTION") {
        "d.ZLONGDESCRIPTION"
    } else {
        "NULL"
    };
    let join_desc = if has_desc && attr_has("ZASSETDESCRIPTION") {
        "LEFT JOIN ZASSETDESCRIPTION d ON d.Z_PK = aa.ZASSETDESCRIPTION"
    } else {
        ""
    };
    let trashed = if has("ZTRASHEDSTATE") {
        "COALESCE(a.ZTRASHEDSTATE,0) = 0"
    } else {
        "1"
    };
    let adjusted = if has("ZHASADJUSTMENTS") {
        "a.ZHASADJUSTMENTS"
    } else {
        "0"
    };
    // Apple marca gli screenshot con il sottotipo 10.
    let screenshot = if has("ZKINDSUBTYPE") {
        "COALESCE(a.ZKINDSUBTYPE,0) = 10"
    } else {
        "0"
    };

    let sql = format!(
        "SELECT a.Z_PK, a.ZUUID, a.ZDIRECTORY, a.ZFILENAME, aa.ZORIGINALFILENAME, a.ZDATECREATED,
                {tz}, a.ZLATITUDE, a.ZLONGITUDE, COALESCE(a.ZFAVORITE,0), COALESCE(a.ZHIDDEN,0),
                COALESCE({adjusted},0), {title}, {caption}, {screenshot}
         FROM {asset_table} a
         LEFT JOIN ZADDITIONALASSETATTRIBUTES aa ON aa.ZASSET = a.Z_PK
         {join_desc}
         WHERE {trashed} AND a.ZFILENAME IS NOT NULL
         ORDER BY a.ZDATECREATED"
    );
    let mut st = c.prepare(&sql).context(tr!(AppleQueryAssets))?;
    let rows = st
        .query_map([], |r| {
            let lat: Option<f64> = r.get(7)?;
            let lon: Option<f64> = r.get(8)?;
            // Apple usa -180 come "nessuna posizione".
            let valid = |v: Option<f64>| v.filter(|x| *x != -180.0 && x.is_finite());
            let (lat, lon) = match (valid(lat), valid(lon)) {
                (Some(a), Some(b)) if !(a == 0.0 && b == 0.0) => (Some(a), Some(b)),
                _ => (None, None),
            };
            Ok(PAsset {
                pk: r.get(0)?,
                uuid: r.get(1)?,
                directory: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                filename: r.get(3)?,
                original_filename: r.get(4)?,
                date: r.get(5)?,
                tz_offset: r.get::<_, Option<i64>>(6)?.map(|v| v as i32),
                lat,
                lon,
                favorite: r.get::<_, i64>(9)? != 0,
                hidden: r.get::<_, i64>(10)? != 0,
                has_adjustments: r.get::<_, i64>(11)? != 0,
                title: r.get(12)?,
                caption: r.get(13)?,
                screenshot: r.get::<_, i64>(14)? != 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

struct PAlbum {
    pk: i64,
    uuid: String,
    title: String,
    is_folder: bool,
    parent: Option<i64>,
}

fn read_albums(c: &Connection) -> Result<Vec<PAlbum>> {
    if !has_table(c, "ZGENERICALBUM") {
        return Ok(vec![]);
    }
    let cols = columns(c, "ZGENERICALBUM");
    let trashed = if cols.iter().any(|c| c == "ZTRASHEDSTATE") {
        "COALESCE(ZTRASHEDSTATE,0)=0"
    } else {
        "1"
    };
    // ZKIND: 2 = album utente, 4000 = cartella. (3999 = radice, esclusa.)
    let mut st = c.prepare(&format!(
        "SELECT Z_PK, ZUUID, ZTITLE, ZKIND, ZPARENTFOLDER FROM ZGENERICALBUM
         WHERE ZKIND IN (2, 4000) AND ZTITLE IS NOT NULL AND {trashed}"
    ))?;
    let rows = st
        .query_map([], |r| {
            Ok(PAlbum {
                pk: r.get(0)?,
                uuid: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                title: r.get(2)?,
                is_folder: r.get::<_, i64>(3)? == 4000,
                parent: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// File collegati a un asset nella cartella `originals/<dir>/`.
struct Files {
    main: PathBuf,
    /// Dimensione dell'originale principale, se letta.
    main_size: Option<u64>,
    live_video: Option<PathBuf>,
    /// Altri originali dello stesso elemento: il RAW di una coppia RAW+JPEG
    /// (`<UUID>.<ext>` o, da Foto 5, `<UUID>_4.<ext>`) e ogni altro file
    /// riconosciuto che comincia con il suo UUID. Diventano elementi a sé.
    extras: Vec<PathBuf>,
    edited: Option<PathBuf>,
    /// Video Live della versione modificata (`<UUID>_2_100_a.mov`).
    edited_live: Option<PathBuf>,
}

/// Il nome del file comincia con l'UUID dell'elemento (seguito da `.` o `_`).
fn belongs_to(name: &str, uuid: &str) -> bool {
    name.strip_prefix(uuid)
        .is_some_and(|rest| rest.starts_with(['.', '_']))
}

fn locate(lib: &Path, a: &PAsset, dir_index: &HashMap<PathBuf, Vec<String>>) -> Option<Files> {
    let originals = if lib.join("originals").exists() {
        lib.join("originals")
    } else {
        lib.join("Masters")
    };
    let dir = originals.join(&a.directory);
    let main = dir.join(&a.filename);
    // Solo "non esiste" vuol dire mancante: un permesso negato (accesso
    // completo al disco non concesso) o un errore del disco si fa vedere
    // come errore di quel file durante l'import, non si nasconde tra i
    // mancanti di iCloud.
    let main_size = match std::fs::metadata(&main) {
        Ok(m) => Some(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => None,
    };
    let mut live_video = None;
    let mut extras = vec![];
    if let Some(entries) = dir_index.get(&dir) {
        let mut names: Vec<&String> = entries
            .iter()
            .filter(|n| belongs_to(n, &a.uuid) && **n != a.filename)
            .collect();
        names.sort();
        for name in names {
            let p = dir.join(name);
            let stem = Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let ext = meta::normalized_ext(&p).unwrap_or_default();
            if live_video.is_none()
                && stem == format!("{}_3", a.uuid)
                && meta::VIDEO_EXT.contains(&ext.as_str())
            {
                live_video = Some(p);
            } else if meta::classify(&p).is_some() {
                // Qualunque altro file riconosciuto: si importa, mai scartato.
                extras.push(p);
            }
            // I file non riconosciuti restano tra quelli non abbinati.
        }
    }
    let mut edited = None;
    let mut edited_live = None;
    if a.has_adjustments {
        let rdir = lib.join("resources/renders").join(&a.directory);
        for suffix in [
            "_1_201_a.jpeg",
            "_1_201_a.heic",
            "_1_201_a.jpg",
            "_2_0_a.mov",
            "_2_0_a.mp4",
        ] {
            let p = rdir.join(format!("{}{suffix}", a.uuid));
            if p.exists() {
                edited = Some(p);
                break;
            }
        }
        let p = rdir.join(format!("{}_2_100_a.mov", a.uuid));
        if p.exists() {
            edited_live = Some(p);
        }
    }
    Some(Files {
        main,
        main_size,
        live_video,
        extras,
        edited,
        edited_live,
    })
}

/// UUID degli elementi nel cestino di Foto: i loro file restano in
/// `originals/` ma non vanno importati (né segnalati come sconosciuti).
fn trashed_uuids(c: &Connection) -> std::collections::HashSet<String> {
    let table = if has_table(c, "ZASSET") {
        "ZASSET"
    } else {
        "ZGENERICASSET"
    };
    if !columns(c, table).iter().any(|n| n == "ZTRASHEDSTATE") {
        return Default::default();
    }
    let Ok(mut st) = c.prepare(&format!(
        "SELECT ZUUID FROM {table} WHERE ZUUID IS NOT NULL AND COALESCE(ZTRASHEDSTATE,0) != 0"
    )) else {
        return Default::default();
    };
    st.query_map([], |r| r.get::<_, String>(0))
        .map(|it| it.flatten().collect())
        .unwrap_or_default()
}

/// Percorso predefinito della libreria di sistema.
pub fn default_library() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let p = PathBuf::from(home).join("Pictures/Photos Library.photoslibrary");
    p.exists().then_some(p)
}

pub fn import_apple_photos(
    lib: &Library,
    photos_lib: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<AppleImportReport> {
    import_apple_photos_with(
        lib,
        photos_lib,
        ImportOptions::default(),
        cancel,
        on_progress,
    )
}

/// Come [`import_apple_photos`], con le opzioni (es. "Importa comunque").
pub fn import_apple_photos_with(
    lib: &Library,
    photos_lib: &Path,
    opts: ImportOptions,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<AppleImportReport> {
    let dbp = photos_lib.join("database/Photos.sqlite");
    if !dbp.exists() {
        bail!(tr!(ApplePhotosNoAccess, path = dbp.display()));
    }
    let mut report = AppleImportReport::default();
    let mut progress = Progress {
        phase: tr!(PhaseReadingApple).into(),
        ..Default::default()
    };
    on_progress(&progress);

    // Annullato durante la preparazione: si esce subito, senza aver scritto nulla.
    let cancelled = |mut report: AppleImportReport,
                     mut progress: Progress,
                     on_progress: &mut dyn FnMut(&Progress)|
     -> Result<AppleImportReport> {
        progress.cancelled = true;
        progress.phase = tr!(PhaseDone).into();
        on_progress(&progress);
        report.progress = progress;
        Ok(report)
    };
    let stop = || cancel.load(Ordering::Relaxed);

    let (c, _snapshot) = open_ro(&dbp).context(tr!(OpeningPhotosDb))?;
    if stop() {
        return cancelled(report, progress, on_progress);
    }
    let assets = read_assets(&c)?;
    if stop() {
        return cancelled(report, progress, on_progress);
    }
    let albums = read_albums(&c)?;
    let join = album_join_table(&c);
    let trashed = trashed_uuids(&c);

    // Indice dei file per cartella (una sola lettura per directory). Le
    // cartelle che non si leggono si segnalano come in un import da
    // cartella (con l'indicazione dell'accesso completo al disco).
    let uuid_layout = photos_lib.join("originals").exists();
    let originals = if uuid_layout {
        photos_lib.join("originals")
    } else {
        photos_lib.join("Masters")
    };
    let mut dir_index: HashMap<PathBuf, Vec<String>> = HashMap::new();
    for entry in walkdir::WalkDir::new(&originals)
        .min_depth(1)
        .into_iter()
        .take_while(|_| !stop())
    {
        match entry {
            Ok(e) => {
                if e.file_type().is_file() {
                    if let Some(parent) = e.path().parent() {
                        dir_index
                            .entry(parent.to_path_buf())
                            .or_default()
                            .push(e.file_name().to_string_lossy().into_owned());
                    }
                }
            }
            Err(err) => {
                if err.loop_ancestor().is_some() {
                    continue;
                }
                let path = err
                    .path()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| originals.clone());
                let io = err
                    .into_io_error()
                    .unwrap_or_else(|| std::io::Error::other("walkdir"));
                let msg = crate::import::unreadable_message(&path, &io);
                progress.unreadable += 1;
                if progress.unreadable_dirs.len() < 200 {
                    progress.unreadable_dirs.push(msg.clone());
                }
                // Già tra le cartelle illeggibili: non è un file non importato.
                progress.log_only(msg);
            }
        }
    }

    // Costruzione degli elementi da importare.
    #[derive(Clone, Copy)]
    enum Role {
        Main(usize),
        Live(usize),
        Extra,
        Edited(usize),
        EditedLive(usize),
    }
    let mut items: Vec<ImportItem> = vec![];
    let mut roles: Vec<Role> = vec![];
    // File di `originals/` presi da qualche elemento.
    let mut used: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for (i, a) in assets.iter().enumerate() {
        if stop() {
            return cancelled(report, progress, on_progress);
        }
        let Some(files) = locate(photos_lib, a, &dir_index) else {
            report.missing_originals += 1;
            if report.missing_examples.len() < 20 {
                report.missing_examples.push(
                    a.original_filename
                        .clone()
                        .unwrap_or_else(|| a.filename.clone()),
                );
            }
            continue;
        };
        // Con il fuso noto la data di Apple è affidabile e prevale (può essere
        // stata corretta a mano). Senza fuso è solo UTC: meglio l'EXIF, e in
        // mancanza di quello l'ora locale di questo computer.
        let utc = a.date.map(|d| d as i64 + APPLE_EPOCH);
        let (taken_at, fallback_taken_at) = match (utc, a.tz_offset) {
            (Some(t), Some(off)) => (Some(t + off as i64), None),
            (Some(t), None) => (None, Some(utc_to_local_naive(t))),
            _ => (None, None),
        };
        let base = ImportItem {
            taken_at,
            fallback_taken_at,
            tz_offset: a.tz_offset,
            lat: a.lat,
            lon: a.lon,
            ..Default::default()
        };
        items.push(ImportItem {
            path: files.main.clone(),
            size: files.main_size,
            source: Some((SOURCE.into(), a.uuid.clone())),
            filename: a.original_filename.clone(),
            favorite: a.favorite,
            hidden: a.hidden,
            title: a.title.clone(),
            caption: a.caption.clone(),
            screenshot: a.screenshot,
            ..base.clone()
        });
        roles.push(Role::Main(i));
        used.insert(files.main.clone());
        used.extend(files.live_video.iter().cloned());
        used.extend(files.extras.iter().cloned());
        if let Some(v) = files.live_video {
            items.push(ImportItem {
                path: v,
                source: Some((SOURCE.into(), format!("{}#live", a.uuid))),
                ..base.clone()
            });
            roles.push(Role::Live(i));
        }
        for x in files.extras {
            let name = a.original_filename.as_deref().map(|f| {
                let stem = Path::new(f)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(f);
                format!(
                    "{stem}.{}",
                    meta::normalized_ext(&x).unwrap_or_default().to_uppercase()
                )
            });
            items.push(ImportItem {
                path: x.clone(),
                source: Some((SOURCE.into(), format!("{}#{}", a.uuid, x.display()))),
                filename: name,
                favorite: a.favorite,
                hidden: a.hidden,
                ..base.clone()
            });
            roles.push(Role::Extra);
        }
        if let Some(e) = files.edited {
            items.push(ImportItem {
                path: e,
                source: Some((SOURCE.into(), format!("{}#edit", a.uuid))),
                ..base.clone()
            });
            roles.push(Role::Edited(i));
        }
        if let Some(e) = files.edited_live {
            items.push(ImportItem {
                path: e,
                source: Some((SOURCE.into(), format!("{}#editlive", a.uuid))),
                ..base.clone()
            });
            roles.push(Role::EditedLive(i));
        }
    }

    // Ogni file di `originals/` è importato o spiegato: quelli rimasti senza
    // elemento si segnalano (i file nascosti e quelli del cestino di Foto no).
    // Solo nella struttura per UUID (`originals/`): nella vecchia `Masters/`
    // i nomi non dicono a quale elemento appartengono. I file accessori di
    // un elemento noto (`<UUID>.aae` con le modifiche, altri file non
    // importabili che cominciano con il suo UUID) gli appartengono: non
    // sono "senza elemento".
    let known_uuids: std::collections::HashSet<&str> =
        assets.iter().map(|a| a.uuid.as_str()).collect();
    let mut unmatched: Vec<String> = dir_index
        .iter()
        .filter(|_| uuid_layout)
        .flat_map(|(dir, names)| names.iter().map(move |n| (dir, n)))
        .filter(|(dir, n)| {
            let owner = n.split(['.', '_']).next().unwrap_or("");
            let owned_sidecar =
                known_uuids.contains(owner) && meta::classify(Path::new(n.as_str())).is_none();
            !n.starts_with('.')
                && !trashed.contains(owner)
                && !owned_sidecar
                && !used.contains(&dir.join(n))
        })
        .map(|(dir, n)| {
            let p = dir.join(n);
            p.strip_prefix(photos_lib)
                .unwrap_or(&p)
                .display()
                .to_string()
        })
        .collect();
    unmatched.sort();

    if stop() {
        return cancelled(report, progress, on_progress);
    }
    if !crate::import::preflight(lib, &items, opts, cancel, &progress, on_progress)? {
        return cancelled(report, progress, on_progress);
    }
    let guard =
        crate::import::ImportGuard::begin_with(lib, items.len(), opts, &mut progress, on_progress)?;
    progress.phase = tr!(PhaseImporting).into();
    // Import e collegamenti: se qualcosa si ferma con un errore, gli
    // originali già scritti si ricontrollano lo stesso (vedi sotto).
    let res = (|| -> Result<()> {
        let ids = import_items(lib, &items, cancel, &mut progress, on_progress)?;

        // Collegamenti: Live Photo, versioni modificate.
        let mut main_id: HashMap<usize, i64> = HashMap::new();
        let mut render_id: HashMap<usize, i64> = HashMap::new();
        for (r, id) in roles.iter().zip(&ids) {
            match (r, id) {
                (Role::Main(i), Some(id)) => {
                    main_id.insert(*i, *id);
                }
                (Role::Edited(i), Some(id)) => {
                    render_id.insert(*i, *id);
                }
                _ => {}
            }
        }
        {
            let db = lib.db();
            // Foto principali: una render modificata identica a un'altra foto
            // (deduplicata) non deve nasconderla dalla griglia.
            let mains: std::collections::HashSet<i64> = main_id.values().copied().collect();
            // Render diventate davvero parti di un elemento con questo import:
            // solo a loro si collega il video Live della modifica.
            let mut components: std::collections::HashSet<i64> = std::collections::HashSet::new();
            db.atomic(|| -> Result<()> {
                for ((r, id), item) in roles.iter().zip(&ids).zip(&items) {
                    let Some(id) = id else { continue };
                    match r {
                        Role::Live(i) => {
                            if let Some(&m) = main_id.get(i) {
                                db.link_live(m, *id)?;
                                report.live_photos += 1;
                            }
                        }
                        Role::Edited(i) => {
                            if let Some(&m) = main_id.get(i) {
                                let Some(hash) = db.asset_hash(*id)? else {
                                    continue;
                                };
                                let ext = meta::normalized_ext(&item.path)
                                    .unwrap_or_else(|| "jpg".into());
                                db.set_edited(m, &hash, &ext)?;
                                // La render è un componente della foto, non un
                                // elemento a sé: a meno che lo stesso file sia
                                // anche una foto principale o un elemento già
                                // importato per conto suo (non va nascosto).
                                if !mains.contains(id) && db.mark_render_component(*id)? {
                                    components.insert(*id);
                                }
                                report.edited += 1;
                            }
                        }
                        // Il video Live della modifica accompagna la render, come
                        // quello originale accompagna la foto: solo se la render
                        // è una parte di questo elemento (non una foto a sé che
                        // per caso ha lo stesso contenuto) e non ha già un suo
                        // video Live, che altrimenti perderebbe.
                        Role::EditedLive(i) => {
                            if let Some(&r) = render_id.get(i) {
                                if r != *id
                                    && components.contains(&r)
                                    && db.live_video_id(r)?.is_none()
                                {
                                    db.link_live(r, *id)?;
                                }
                            }
                        }
                        _ => {}
                    }
                }

                // Album e cartelle, mantenendo la gerarchia.
                let now = chrono::Utc::now().timestamp();
                let mut album_map: HashMap<i64, i64> = HashMap::new();
                let by_pk: HashMap<i64, &PAlbum> = albums.iter().map(|a| (a.pk, a)).collect();
                // Prima le cartelle (in ordine di profondità), poi gli album.
                fn depth(a: &PAlbum, by_pk: &HashMap<i64, &PAlbum>) -> usize {
                    let mut d = 0;
                    let mut cur = a.parent;
                    while let Some(p) = cur.and_then(|p| by_pk.get(&p)) {
                        d += 1;
                        cur = p.parent;
                        if d > 32 {
                            break;
                        }
                    }
                    d
                }
                let mut sorted: Vec<&PAlbum> = albums.iter().collect();
                sorted.sort_by_key(|a| (depth(a, &by_pk), !a.is_folder));
                for a in sorted {
                    let parent = a.parent.and_then(|p| album_map.get(&p).copied());
                    let uuid = format!("{SOURCE}:{}", a.uuid);
                    let id = db.create_album(&a.title, parent, a.is_folder, now, Some(&uuid))?;
                    album_map.insert(a.pk, id);
                    if !a.is_folder {
                        report.albums += 1;
                    }
                }
                if let Some((table, acol, scol, order)) = join {
                    let pk_to_asset: HashMap<i64, i64> = assets
                        .iter()
                        .enumerate()
                        .filter_map(|(i, a)| main_id.get(&i).map(|id| (a.pk, *id)))
                        .collect();
                    let order = order.unwrap_or_else(|| "0".into());
                    let mut st = c.prepare(&format!(
                        "SELECT {a}, {s} FROM {t} ORDER BY {a}, {o}",
                        a = q(&acol),
                        s = q(&scol),
                        t = q(&table),
                        o = if order == "0" {
                            order.clone()
                        } else {
                            q(&order)
                        }
                    ))?;
                    let pairs: Vec<(i64, i64)> = st
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .filter_map(|x| x.ok())
                        .collect();
                    let mut grouped: HashMap<i64, Vec<i64>> = HashMap::new();
                    for (alb, ast) in pairs {
                        if let (Some(&al), Some(&as_)) =
                            (album_map.get(&alb), pk_to_asset.get(&ast))
                        {
                            grouped.entry(al).or_default().push(as_);
                        }
                    }
                    for (al, list) in grouped {
                        db.add_to_album(al, &list)?;
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    })();
    let log_source = tr!(LogSourceApple, path = photos_lib.display());
    if let Err(e) = res {
        guard.finish_failed(lib, &mut progress, on_progress);
        progress.log_only(format!("{e:#}"));
        crate::import::write_log(lib, &mut progress, &log_source);
        return Err(e);
    }
    guard.finish(lib, &mut progress, on_progress);
    // Solo nel registro: l'interfaccia li mostra a parte (`unmatched`), non
    // sono tra i file non riusciti.
    for u in &unmatched {
        progress.log_only(tr!(AppleUnmatched, path = u));
    }
    progress.phase = tr!(PhaseDone).into();
    on_progress(&progress);
    crate::import::write_log(lib, &mut progress, &log_source);
    report.unmatched = unmatched;

    report.progress = progress;
    Ok(report)
}

/// Secondi UTC → ora locale "ingenua" (come l'EXIF), col fuso di questo computer.
fn utc_to_local_naive(t: i64) -> i64 {
    use chrono::{Offset, TimeZone};
    let off = chrono::DateTime::from_timestamp(t, 0)
        .map(|d| {
            chrono::Local
                .offset_from_utc_datetime(&d.naive_utc())
                .fix()
                .local_minus_utc()
        })
        .unwrap_or(0);
    t + off as i64
}
