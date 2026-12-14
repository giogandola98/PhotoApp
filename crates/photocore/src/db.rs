//! Catalogo SQLite: metadati, album (solo riferimenti), mappatura sorgenti.

use crate::store::{is_valid_hash, Codec, Damage, KnownBlob};
use crate::tr;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::path::Path;

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA journal_size_limit = 67108864;

CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE TABLE IF NOT EXISTS blobs (
    hash        TEXT PRIMARY KEY,
    codec       TEXT NOT NULL,
    orig_size   INTEGER NOT NULL,
    stored_size INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS assets (
    id            INTEGER PRIMARY KEY,
    hash          TEXT NOT NULL UNIQUE REFERENCES blobs(hash),
    kind          TEXT NOT NULL,              -- image | raw | video
    filename      TEXT NOT NULL,
    ext           TEXT NOT NULL,
    width         INTEGER,
    height        INTEGER,
    orientation   INTEGER,
    taken_at      INTEGER NOT NULL,           -- secondi, ora locale "naive"
    tz_offset     INTEGER,                    -- secondi rispetto a UTC, se noto
    lat           REAL,
    lon           REAL,
    make          TEXT,
    model         TEXT,
    lens          TEXT,
    duration_ms   INTEGER,
    favorite      INTEGER NOT NULL DEFAULT 0,
    hidden        INTEGER NOT NULL DEFAULT 0,
    trashed_at    INTEGER,
    imported_at   INTEGER NOT NULL,
    title         TEXT,
    caption       TEXT,
    live_video_id INTEGER REFERENCES assets(id),   -- Live Photo: foto -> clip
    is_component  INTEGER NOT NULL DEFAULT 0,      -- clip di Live Photo, non in griglia
    edited_hash   TEXT REFERENCES blobs(hash),     -- versione modificata importata
    edited_ext    TEXT,
    adjustments   TEXT                             -- modifiche non distruttive (JSON)
);
CREATE INDEX IF NOT EXISTS assets_taken ON assets(taken_at DESC);
CREATE INDEX IF NOT EXISTS assets_geo ON assets(lat, lon) WHERE lat IS NOT NULL;

CREATE TABLE IF NOT EXISTS albums (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    parent_id   INTEGER REFERENCES albums(id) ON DELETE CASCADE,
    is_folder   INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    position    INTEGER NOT NULL DEFAULT 0,
    source_uuid TEXT UNIQUE
);

CREATE TABLE IF NOT EXISTS album_assets (
    album_id INTEGER NOT NULL REFERENCES albums(id) ON DELETE CASCADE,
    asset_id INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
    position INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (album_id, asset_id)
);
CREATE INDEX IF NOT EXISTS album_assets_asset ON album_assets(asset_id);

-- Elementi di Apple Foto eliminati definitivamente: un nuovo import non li riporta.
CREATE TABLE IF NOT EXISTS tombstones (
    source    TEXT NOT NULL,
    source_id TEXT NOT NULL,
    PRIMARY KEY (source, source_id)
);

CREATE TABLE IF NOT EXISTS source_map (
    source    TEXT NOT NULL,
    source_id TEXT NOT NULL,
    asset_id  INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
    PRIMARY KEY (source, source_id)
);

-- Originali che l'ultima verifica ha trovato rovinati ('corrupt': il
-- contenuto non torna) o illeggibili ('unreadable': errore del disco, disco
-- scollegato): un nuovo import dalla sorgente li ricontrolla e, se serve, li
-- riscrive. (Tabelle aggiunte senza cambiare versione: le versioni
-- precedenti le ignorano.) Nessun vincolo sui valori di `kind`: una versione
-- futura potrebbe aggiungerne; quelli sconosciuti si leggono come
-- illeggibili (vedi `Damage::parse`).
CREATE TABLE IF NOT EXISTS damaged (
    hash     TEXT PRIMARY KEY,
    kind     TEXT NOT NULL DEFAULT 'corrupt',
    found_at INTEGER NOT NULL
) WITHOUT ROWID;

-- Originali eliminati dal catalogo il cui file non si è potuto cancellare
-- (Windows: file aperto da un altro programma): si riprova all'apertura.
CREATE TABLE IF NOT EXISTS pending_deletes (
    hash TEXT PRIMARY KEY
) WITHOUT ROWID;
"#;

/// Dati di un nuovo asset da inserire.
#[derive(Debug, Clone, Default)]
pub struct NewAsset {
    pub hash: String,
    pub kind: String,
    pub filename: String,
    pub ext: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub orientation: Option<u16>,
    pub taken_at: i64,
    pub tz_offset: Option<i32>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    pub duration_ms: Option<u64>,
    pub favorite: bool,
    pub hidden: bool,
    pub title: Option<String>,
    pub caption: Option<String>,
    pub iso: Option<u32>,
    pub exposure: Option<f64>,
    pub fnumber: Option<f64>,
    pub focal: Option<f64>,
    pub screenshot: bool,
}

/// Dati di scatto letti dal file (anche a posteriori, per i cataloghi vecchi).
#[derive(Debug, Clone, Default, Serialize)]
pub struct ShotInfo {
    pub iso: Option<u32>,
    pub exposure: Option<f64>,
    pub fnumber: Option<f64>,
    pub focal: Option<f64>,
}

/// Riga compatta per la griglia (serializzata come array per leggerezza).
#[derive(Debug, Clone, Serialize)]
pub struct GridItem(
    pub i64,          // id
    pub i64,          // taken_at
    pub u32,          // width
    pub u32,          // height
    pub &'static str, // kind
    pub bool,         // favorite
    pub bool,         // live photo
    pub u32,          // versione delle regolazioni (per invalidare le miniature)
);

/// Byte per elemento nella forma binaria della griglia (vedi [`grid_bytes`]).
pub const GRID_RECORD: usize = 16;

/// Griglia in forma binaria per l'interfaccia: 16 byte per elemento,
/// little-endian, senza intestazione. 0: f64 data di scatto (secondi);
/// 8: u32 id; 12: u16 versione delle regolazioni; 14: u8 flag (bit 0-1
/// tipo: 0 foto, 1 RAW, 2 video; bit 2 preferito; bit 3 Live Photo); 15: 0.
/// Decine di migliaia di elementi passano così in pochi centinaia di KB,
/// senza JSON da costruire e da leggere.
pub fn grid_bytes(items: &[GridItem]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(items.len() * GRID_RECORD);
    for g in items {
        let id =
            u32::try_from(g.0).map_err(|_| anyhow::anyhow!(tr!(GridIdOutOfRange, id = g.0)))?;
        let kind: u8 = match crate::meta::Kind::parse(g.4) {
            crate::meta::Kind::Image => 0,
            crate::meta::Kind::Raw => 1,
            crate::meta::Kind::Video => 2,
        };
        let flags = kind | (u8::from(g.5) << 2) | (u8::from(g.6) << 3);
        out.extend_from_slice(&(g.1 as f64).to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
        // La versione serve solo a invalidare la cache: basta che cambi.
        out.extend_from_slice(&(g.7 as u16).to_le_bytes());
        out.push(flags);
        out.push(0);
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
pub struct MapPoint(pub i64, pub f64, pub f64); // id, lat, lon

#[derive(Debug, Clone, Serialize)]
pub struct AssetDetail {
    pub id: i64,
    pub hash: String,
    pub kind: String,
    pub filename: String,
    pub ext: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub taken_at: i64,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    pub duration_ms: Option<u64>,
    pub favorite: bool,
    pub codec: String,
    pub orig_size: u64,
    pub stored_size: u64,
    pub live_video_id: Option<i64>,
    pub edited_hash: Option<String>,
    pub edited_ext: Option<String>,
    pub orientation: Option<u16>,
    pub adjustments: Option<String>,
    pub tz_offset: Option<i32>,
    pub title: Option<String>,
    pub caption: Option<String>,
    pub hidden: bool,
    pub screenshot: bool,
    pub shot: ShotInfo,
    /// I dati di scatto sono già stati letti dal file.
    pub exif_read: bool,
    /// Esiste una versione modificata in Apple Foto (anche se ora si mostra l'originale).
    pub has_apple_edit: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Album {
    pub id: i64,
    pub name: String,
    pub parent_id: Option<i64>,
    pub is_folder: bool,
    pub count: i64,
    pub cover: Option<i64>,
    pub sort: AlbumSort,
}

/// Ordine delle foto in un album.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlbumSort {
    /// Più recenti in cima, come il resto dell'app.
    Newest,
    Oldest,
    /// Ordine scelto dall'utente (o quello di Apple Foto all'import).
    Manual,
}

impl AlbumSort {
    fn from_i64(v: i64) -> Self {
        match v {
            1 => Self::Oldest,
            2 => Self::Manual,
            _ => Self::Newest,
        }
    }
    fn to_i64(self) -> i64 {
        match self {
            Self::Newest => 0,
            Self::Oldest => 1,
            Self::Manual => 2,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    pub assets: i64,
    pub photos: i64,
    pub videos: i64,
    pub raws: i64,
    pub orig_bytes: i64,
    pub stored_bytes: i64,
    pub geotagged: i64,
}

/// Filtro per la griglia.
#[derive(Debug, Clone, Copy)]
pub enum Filter {
    All,
    Favorites,
    Videos,
    Raw,
    Hidden,
    Trash,
    Screenshots,
    Album(i64),
    Person(i64),
}

/// Una persona riconosciuta (con o senza nome).
#[derive(Debug, Clone, Serialize)]
pub struct Person {
    pub id: i64,
    pub name: Option<String>,
    /// Foto in cui compare (visibili).
    pub count: i64,
    /// Volto da usare come immagine.
    pub face: i64,
}

/// Un volto in una foto, per il visualizzatore.
#[derive(Debug, Clone, Serialize)]
pub struct FaceInfo {
    pub id: i64,
    /// x, y, larghezza, altezza in frazioni dell'immagine.
    pub rect: [f64; 4],
    pub person_id: Option<i64>,
    pub name: Option<String>,
}

/// Volto da raggruppare: (id, persona, scelta manuale, vettore).
#[cfg(test)]
pub type FaceVec = (i64, Option<i64>, bool, Vec<f32>);

pub struct Db {
    pub(crate) conn: Connection,
    /// Modifiche fatte dall'utente a persone e volti da questa connessione
    /// (nomi, unioni, correzioni): l'analisi dei volti rifà il raggruppamento
    /// completo solo se nel frattempo ne è avvenuta qualcuna.
    person_edits: std::cell::Cell<u64>,
}

/// Riga della griglia (colonne nell'ordine di `GRID_COLS`), senza allocare
/// una stringa per il tipo a ogni riga.
fn grid_row(r: &rusqlite::Row) -> rusqlite::Result<GridItem> {
    let kind = crate::meta::Kind::parse(r.get_ref(4)?.as_str().unwrap_or("image")).as_str();
    Ok(GridItem(
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        kind,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
    ))
}

/// Colonne lette da [`grid_row`].
const GRID_COLS: &str = "a.id, a.taken_at, COALESCE(a.width,0), COALESCE(a.height,0), a.kind,
                         a.favorite, a.live_video_id IS NOT NULL, a.adj_ver";

/// Blob liberato da un purge: (hash, byte occupati sul disco).
pub type FreedBlob = (String, u64);

/// Esito di un'eliminazione definitiva nel catalogo: i file collegati vanno
/// poi cancellati dal chiamante.
#[derive(Debug, Default)]
pub struct Purged {
    /// Elementi scelti ed eliminati (non le parti collegate).
    pub ids: Vec<i64>,
    /// Blob non più usati da nessuno.
    pub freed: Vec<FreedBlob>,
    /// Volti eliminati con gli elementi, con il loro vettore (ritagli in
    /// cache da cancellare, raggruppamento in memoria da aggiornare).
    pub faces: Vec<RemovedFace>,
}

/// Fotografia del catalogo per ricostruire il raggruppamento dei volti
/// (vedi [`Db::face_cluster_snapshot`]).
pub struct FaceClusterSnapshot {
    pub sums: Vec<(i64, Vec<f32>)>,
    pub unassigned: Vec<(i64, Vec<f32>)>,
    /// Volti contati in `sums` o in `unassigned`.
    pub ids: std::collections::HashSet<i64>,
}

/// Volto tolto dal catalogo.
#[derive(Debug, Clone, PartialEq)]
pub struct RemovedFace {
    pub id: i64,
    /// Persona a cui apparteneva: il suo vettore esce dal centro di quella
    /// persona nel raggruppamento in memoria.
    pub person: Option<i64>,
    pub embedding: Vec<f32>,
}

/// Legge un volto eliminato da una riga `id, embedding, person_id`.
fn removed_face(r: &rusqlite::Row) -> rusqlite::Result<RemovedFace> {
    Ok(RemovedFace {
        id: r.get(0)?,
        embedding: crate::faces::embedding_from_bytes(r.get_ref(1)?.as_blob()?),
        person: r.get(2)?,
    })
}

/// Chiave in `meta` del contatore delle cache dell'interfaccia.
const CACHE_GEN: &str = "cache_gen";

/// Memoria mappata per le letture del catalogo (solo sul disco di sistema).
const MMAP_SIZE: i64 = 268_435_456;

/// Cache delle pagine per connessione, in KiB (valore negativo di SQLite):
/// 32 MB in generale (sul disco di sistema c'è anche la memoria mappata) e
/// per ognuno dei lettori; 128 MB solo per la connessione di scrittura fuori
/// dal disco di sistema, dove ogni pagina non in cache è una lettura dal
/// disco (con tre lettori, 128 MB ciascuno sarebbe mezzo GB).
const CACHE_KIB_BOOT: i64 = 32_768;
const CACHE_KIB_OTHER: i64 = 131_072;
const CACHE_KIB_READER: i64 = 32_768;

/// Versione del formato del catalogo che questa build sa gestire.
pub const SCHEMA_VERSION: i64 = 5;

/// Nomi di file tipici degli screenshot (macOS, iOS, Windows, Android, in
/// varie lingue). Confronto senza maiuscole.
pub const SCREENSHOT_PREFIXES: &[&str] = &[
    "screenshot",
    "screen shot",
    "schermata",
    "istantanea schermo",
    "bildschirmfoto",
    "captura de pantalla",
    "capture d",
    "schermafbeelding",
    "skärmavbild",
];

/// Riconoscimento degli screenshot da nome, formato e assenza di fotocamera.
pub fn looks_like_screenshot(
    filename: &str,
    ext: &str,
    make: Option<&str>,
    user_comment: Option<&str>,
) -> bool {
    let name = filename.to_lowercase();
    SCREENSHOT_PREFIXES.iter().any(|p| name.starts_with(p))
        || user_comment.is_some_and(|c| c.trim().eq_ignore_ascii_case("screenshot"))
        || (ext == "png" && make.is_none())
}

/// Aggiornamenti del catalogo, uno per versione: l'indice `i` porta dalla
/// versione `i + 1` alla `i + 2`. Si aggiungono solo in fondo, mai modificati.
const MIGRATIONS: &[&str] = &[
    // v2: dati di scatto, screenshot, ricerca a testo libero.
    r#"
    ALTER TABLE assets ADD COLUMN iso INTEGER;
    ALTER TABLE assets ADD COLUMN exposure REAL;
    ALTER TABLE assets ADD COLUMN fnumber REAL;
    ALTER TABLE assets ADD COLUMN focal REAL;
    ALTER TABLE assets ADD COLUMN exif_read INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE assets ADD COLUMN screenshot INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE assets ADD COLUMN use_original INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE albums ADD COLUMN cover_id INTEGER REFERENCES assets(id) ON DELETE SET NULL;
    ALTER TABLE albums ADD COLUMN sort INTEGER NOT NULL DEFAULT 0;
    UPDATE assets SET screenshot = 1 WHERE is_component = 0 AND kind = 'image' AND (
        (ext = 'png' AND make IS NULL)
        OR lower(filename) LIKE 'screenshot%' OR lower(filename) LIKE 'screen shot%'
        OR lower(filename) LIKE 'schermata%' OR lower(filename) LIKE 'istantanea schermo%'
        OR lower(filename) LIKE 'bildschirmfoto%' OR lower(filename) LIKE 'captura de pantalla%'
        OR lower(filename) LIKE 'capture d%' OR lower(filename) LIKE 'schermafbeelding%'
        OR lower(filename) LIKE 'skärmavbild%');
    CREATE VIRTUAL TABLE assets_fts USING fts5(
        filename, title, caption, camera,
        tokenize = 'unicode61 remove_diacritics 2'
    );
    INSERT INTO assets_fts(rowid, filename, title, caption, camera)
        SELECT id, filename, COALESCE(title,''), COALESCE(caption,''),
               trim(COALESCE(make,'') || ' ' || COALESCE(model,'') || ' ' || COALESCE(lens,''))
        FROM assets;
    CREATE TRIGGER assets_fts_ins AFTER INSERT ON assets BEGIN
        INSERT INTO assets_fts(rowid, filename, title, caption, camera) VALUES (new.id, new.filename,
            COALESCE(new.title,''), COALESCE(new.caption,''),
            trim(COALESCE(new.make,'') || ' ' || COALESCE(new.model,'') || ' ' || COALESCE(new.lens,'')));
    END;
    CREATE TRIGGER assets_fts_del AFTER DELETE ON assets BEGIN
        DELETE FROM assets_fts WHERE rowid = old.id;
    END;
    CREATE TRIGGER assets_fts_upd AFTER UPDATE OF filename, title, caption, make, model, lens ON assets BEGIN
        UPDATE assets_fts SET filename = new.filename, title = COALESCE(new.title,''),
            caption = COALESCE(new.caption,''),
            camera = trim(COALESCE(new.make,'') || ' ' || COALESCE(new.model,'') || ' ' || COALESCE(new.lens,''))
        WHERE rowid = new.id;
    END;
    CREATE INDEX IF NOT EXISTS assets_screenshot ON assets(taken_at DESC) WHERE screenshot = 1;
    "#,
    // v3: volti e persone.
    r#"
    CREATE TABLE persons (
        id         INTEGER PRIMARY KEY,
        name       TEXT,
        hidden     INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE faces (
        -- AUTOINCREMENT: gli id non si riusano (i ritagli in cache sono per id).
        id        INTEGER PRIMARY KEY AUTOINCREMENT,
        asset_id  INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
        x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
        score     REAL NOT NULL,
        embedding BLOB NOT NULL,
        person_id INTEGER REFERENCES persons(id) ON DELETE SET NULL,
        -- 1 = scelta fatta dall'utente: il raggruppamento automatico non la tocca.
        manual    INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX faces_asset ON faces(asset_id);
    CREATE INDEX faces_person ON faces(person_id);
    ALTER TABLE assets ADD COLUMN faces_ver INTEGER NOT NULL DEFAULT 0;
    "#,
    // v4: indici per le operazioni lente su librerie grandi.
    r#"
    -- Eliminazione definitiva: ricerca delle parti collegate e delle sorgenti
    -- (senza indice: ~400 ms per elemento, con: frazioni di millisecondo).
    CREATE INDEX assets_live ON assets(live_video_id) WHERE live_video_id IS NOT NULL;
    CREATE INDEX assets_edited ON assets(edited_hash) WHERE edited_hash IS NOT NULL;
    -- Foto da analizzare per i volti: stesso predicato di faces_pending/faces_progress.
    -- (Per SQLite un indice parziale "copre" una query solo se anche le
    -- colonne del suo filtro sono tra quelle dell'indice: vale per tutti.)
    CREATE INDEX assets_faces_todo ON assets(faces_ver, taken_at DESC, kind, trashed_at, is_component, screenshot)
        WHERE kind != 'video' AND is_component = 0 AND trashed_at IS NULL AND screenshot = 0;
    -- Persone: elenco, conteggi e volto di copertina senza leggere i vettori.
    DROP INDEX IF EXISTS faces_person;
    CREATE INDEX faces_person_cov ON faces(person_id, asset_id, manual, score, w);
    -- Viste filtrate: RAW, nascosti, cestino.
    CREATE INDEX assets_raw ON assets(taken_at DESC, id DESC, trashed_at, hidden) WHERE kind = 'raw';
    CREATE INDEX assets_hidden ON assets(taken_at DESC, id DESC) WHERE hidden = 1;
    CREATE INDEX assets_trash ON assets(trashed_at DESC) WHERE trashed_at IS NOT NULL;
    -- Mappa: indice "coprente" con lo stesso filtro della query dei punti.
    DROP INDEX IF EXISTS assets_geo;
    CREATE INDEX assets_geo ON assets(lat, lon, trashed_at, hidden, is_component)
        WHERE lat IS NOT NULL AND trashed_at IS NULL AND hidden = 0 AND is_component = 0;
    -- Griglia principale: con trashed_at l'indice diventa davvero coprente.
    DROP INDEX IF EXISTS assets_grid;
    CREATE INDEX assets_grid ON assets(taken_at DESC, id DESC, width, height, kind,
        favorite, live_video_id, adj_ver, trashed_at, hidden, is_component) WHERE trashed_at IS NULL AND hidden=0 AND is_component=0;
    -- Sorgenti ed eliminazioni ricordate: la chiave è già la riga, senza
    -- rowid i testi (percorsi, UUID) non sono salvati due volte.
    CREATE TABLE tombstones_new (
        source    TEXT NOT NULL,
        source_id TEXT NOT NULL,
        PRIMARY KEY (source, source_id)
    ) WITHOUT ROWID;
    INSERT INTO tombstones_new SELECT source, source_id FROM tombstones;
    DROP TABLE tombstones;
    ALTER TABLE tombstones_new RENAME TO tombstones;
    CREATE TABLE source_map_new (
        source    TEXT NOT NULL,
        source_id TEXT NOT NULL,
        asset_id  INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
        PRIMARY KEY (source, source_id)
    ) WITHOUT ROWID;
    INSERT INTO source_map_new SELECT source, source_id, asset_id FROM source_map;
    DROP TABLE source_map;
    ALTER TABLE source_map_new RENAME TO source_map;
    CREATE INDEX source_map_asset ON source_map(asset_id);
    "#,
    // v5: struttura unica per tutte le funzioni della 0.1.6 (stelline e
    // parole chiave, doppioni, album smart, annulla, ricordi e luoghi).
    // Congelata dalla pubblicazione della 0.1.6: da lì le correzioni vanno
    // in una v6, mai qui.
    r#"
    -- Stelline (0 = nessuna, 1..5).
    ALTER TABLE assets ADD COLUMN rating INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN 0 AND 5);
    -- Impronte percettive a 64 bit (pHash e dHash) per i doppioni.
    ALTER TABLE assets ADD COLUMN phash INTEGER;
    ALTER TABLE assets ADD COLUMN dhash INTEGER;
    -- Versione dell'analisi comune (pHash, luogo, ...) già fatta sulla foto.
    ALTER TABLE assets ADD COLUMN analysis_ver INTEGER NOT NULL DEFAULT 0;
    -- Luogo dal gazetteer offline (id GeoNames) e paese (ISO 3166-1 alfa-2).
    ALTER TABLE assets ADD COLUMN place_id INTEGER;
    ALTER TABLE assets ADD COLUMN country TEXT;
    -- Album smart: regole in JSON; NULL = album normale.
    ALTER TABLE albums ADD COLUMN rules TEXT CHECK (rules IS NULL OR json_valid(rules));

    -- Parole chiave ad albero (come in Lightroom: "Luoghi|Italia|Roma"), al
    -- massimo 8 livelli. A una foto si collegano solo le parole scelte: gli
    -- antenati entrano da soli nella ricerca (vedi `keyword_chain`).
    -- `name_key` è il nome in minuscolo calcolato dall'app (anche per lettere
    -- non ASCII, che NOCASE non confronta): due fratelli non hanno lo stesso.
    CREATE TABLE keywords (
        id         INTEGER PRIMARY KEY,
        name       TEXT NOT NULL,
        name_key   TEXT NOT NULL,
        parent_id  INTEGER REFERENCES keywords(id) ON DELETE CASCADE,
        created_at INTEGER NOT NULL,
        CHECK (name <> '' AND instr(name, '|') = 0 AND name_key <> ''),
        CHECK (parent_id IS NULL OR parent_id <> id)
    );
    CREATE UNIQUE INDEX keywords_name ON keywords(COALESCE(parent_id, 0), name_key);
    CREATE INDEX keywords_parent ON keywords(parent_id) WHERE parent_id IS NOT NULL;
    CREATE TABLE asset_keywords (
        asset_id   INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
        keyword_id INTEGER NOT NULL REFERENCES keywords(id) ON DELETE CASCADE,
        PRIMARY KEY (asset_id, keyword_id)
    ) WITHOUT ROWID;
    CREATE INDEX asset_keywords_kw ON asset_keywords(keyword_id, asset_id);

    -- Coppie che l'utente ha detto non essere doppioni (a < b).
    CREATE TABLE dup_ignored (
        a INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
        b INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
        PRIMARY KEY (a, b),
        CHECK (a < b)
    ) WITHOUT ROWID;
    CREATE INDEX dup_ignored_b ON dup_ignored(b);

    -- Operazioni annullabili sul catalogo (modifiche di più foto insieme):
    -- payload JSON compresso con zstd; `undone` = 1 se annullata (si può
    -- ripetere). Se ne tengono poche, le più recenti.
    -- `kind` dice che operazione è, `fmt` la versione del formato del
    -- payload: una versione futura riconosce (o rifiuta) quelli vecchi.
    CREATE TABLE undo_log (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        created_at INTEGER NOT NULL,
        kind       TEXT NOT NULL,
        fmt        INTEGER NOT NULL DEFAULT 1,
        label      TEXT NOT NULL,
        payload    BLOB NOT NULL,
        undone     INTEGER NOT NULL DEFAULT 0
    );

    -- Ricordi e viaggi. `key` (tipo, giorno di inizio, luogo) resta uguale
    -- quando si ricalcolano, così le scelte dell'utente (titolo, copertina,
    -- nascosto) sopravvivono.
    CREATE TABLE memories (
        id         INTEGER PRIMARY KEY,
        kind       TEXT NOT NULL,
        key        TEXT NOT NULL UNIQUE,
        title      TEXT,
        user_title INTEGER NOT NULL DEFAULT 0,
        start_at   INTEGER NOT NULL,
        end_at     INTEGER NOT NULL,
        place_id   INTEGER,
        country    TEXT,
        cover_id   INTEGER REFERENCES assets(id) ON DELETE SET NULL,
        user_cover INTEGER NOT NULL DEFAULT 0,
        hidden     INTEGER NOT NULL DEFAULT 0,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX memories_start ON memories(start_at DESC);
    CREATE TABLE memory_assets (
        memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
        asset_id  INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
        PRIMARY KEY (memory_id, asset_id)
    ) WITHOUT ROWID;
    CREATE INDEX memory_assets_asset ON memory_assets(asset_id);

    -- Indice parziale: le query devono contenere `rating > 0` per usarlo.
    CREATE INDEX assets_rating ON assets(rating, taken_at DESC) WHERE rating > 0;
    CREATE INDEX assets_place ON assets(place_id) WHERE place_id IS NOT NULL;
    CREATE INDEX assets_analysis ON assets(analysis_ver);

    -- Parola chiave con i suoi antenati (a1 = genitore, fino a 8 livelli
    -- sopra) e il testo per la ricerca (nomi di tutto il percorso, al
    -- massimo 8). `a8` serve solo a riconoscere un nono livello. Senza CTE:
    -- nei trigger SQLite non le ammette.
    CREATE VIEW keyword_chain(id, a1, a2, a3, a4, a5, a6, a7, a8, text) AS
        SELECT k0.id, k1.id, k2.id, k3.id, k4.id, k5.id, k6.id, k7.id, k8.id,
               trim(k0.name || ' ' || COALESCE(k1.name,'') || ' ' || COALESCE(k2.name,'') || ' ' ||
                    COALESCE(k3.name,'') || ' ' || COALESCE(k4.name,'') || ' ' || COALESCE(k5.name,'') || ' ' ||
                    COALESCE(k6.name,'') || ' ' || COALESCE(k7.name,''))
        FROM keywords k0
        LEFT JOIN keywords k1 ON k1.id = k0.parent_id
        LEFT JOIN keywords k2 ON k2.id = k1.parent_id
        LEFT JOIN keywords k3 ON k3.id = k2.parent_id
        LEFT JOIN keywords k4 ON k4.id = k3.parent_id
        LEFT JOIN keywords k5 ON k5.id = k4.parent_id
        LEFT JOIN keywords k6 ON k6.id = k5.parent_id
        LEFT JOIN keywords k7 ON k7.id = k6.parent_id
        LEFT JOIN keywords k8 ON k8.id = k7.parent_id;
    -- Niente cicli e niente oltre gli 8 livelli, nemmeno spostando un ramo
    -- con i suoi discendenti.
    CREATE TRIGGER keywords_depth_ins BEFORE INSERT ON keywords
    WHEN new.parent_id IS NOT NULL BEGIN
        SELECT RAISE(ABORT, 'keyword too deep')
        WHERE (SELECT a7 FROM keyword_chain WHERE id = new.parent_id) IS NOT NULL;
    END;
    CREATE TRIGGER keywords_cycle_upd BEFORE UPDATE OF parent_id ON keywords
    WHEN new.parent_id IS NOT NULL AND new.parent_id IS NOT old.parent_id BEGIN
        SELECT RAISE(ABORT, 'keyword cycle')
        WHERE new.parent_id = new.id OR EXISTS (SELECT 1 FROM keyword_chain c WHERE c.id = new.parent_id
            AND new.id IN (c.a1, c.a2, c.a3, c.a4, c.a5, c.a6, c.a7));
        SELECT RAISE(ABORT, 'keyword too deep')
        WHERE (SELECT a7 FROM keyword_chain WHERE id = new.parent_id) IS NOT NULL;
    END;
    -- Dopo lo spostamento: un discendente finito al nono livello annulla
    -- tutto (prima nessuno ci arrivava, quindi viene dal ramo spostato).
    CREATE TRIGGER keywords_depth_upd AFTER UPDATE OF parent_id ON keywords
    WHEN new.parent_id IS NOT NULL AND new.parent_id IS NOT old.parent_id BEGIN
        SELECT RAISE(ABORT, 'keyword too deep')
        WHERE EXISTS (SELECT 1 FROM keyword_chain c WHERE c.a8 IS NOT NULL
            AND new.id IN (c.id, c.a1, c.a2, c.a3, c.a4, c.a5, c.a6, c.a7));
    END;

    -- Ricerca a testo libero con le parole chiave (tutti i livelli del
    -- percorso, separati da spazi). `extra`: testo aggiunto da funzioni
    -- future (luoghi, persone) senza ricostruire la tabella.
    DROP TRIGGER IF EXISTS assets_fts_ins;
    DROP TRIGGER IF EXISTS assets_fts_del;
    DROP TRIGGER IF EXISTS assets_fts_upd;
    DROP TABLE IF EXISTS assets_fts;
    CREATE VIRTUAL TABLE assets_fts USING fts5(
        filename, title, caption, camera, keywords, extra,
        tokenize = 'unicode61 remove_diacritics 2'
    );
    INSERT INTO assets_fts(rowid, filename, title, caption, camera, keywords, extra)
        SELECT id, filename, COALESCE(title,''), COALESCE(caption,''),
               trim(COALESCE(make,'') || ' ' || COALESCE(model,'') || ' ' || COALESCE(lens,'')), '', ''
        FROM assets;
    CREATE TRIGGER assets_fts_ins AFTER INSERT ON assets BEGIN
        INSERT INTO assets_fts(rowid, filename, title, caption, camera, keywords, extra) VALUES (new.id, new.filename,
            COALESCE(new.title,''), COALESCE(new.caption,''),
            trim(COALESCE(new.make,'') || ' ' || COALESCE(new.model,'') || ' ' || COALESCE(new.lens,'')), '', '');
    END;
    CREATE TRIGGER assets_fts_del AFTER DELETE ON assets BEGIN
        DELETE FROM assets_fts WHERE rowid = old.id;
    END;
    CREATE TRIGGER assets_fts_upd AFTER UPDATE OF filename, title, caption, make, model, lens ON assets BEGIN
        UPDATE assets_fts SET filename = new.filename, title = COALESCE(new.title,''),
            caption = COALESCE(new.caption,''),
            camera = trim(COALESCE(new.make,'') || ' ' || COALESCE(new.model,'') || ' ' || COALESCE(new.lens,''))
        WHERE rowid = new.id;
    END;
    -- Testo delle parole chiave di una foto (con gli antenati), ricalcolato
    -- quando cambiano i collegamenti, il nome o la posizione di una parola
    -- chiave. Le modifiche in blocco conviene farle per foto, in una sola
    -- transazione: ogni collegamento riscrive la riga FTS della foto.
    CREATE TRIGGER asset_keywords_fts_ins AFTER INSERT ON asset_keywords BEGIN
        UPDATE assets_fts SET keywords = COALESCE((SELECT group_concat(c.text, ' ')
            FROM asset_keywords ak JOIN keyword_chain c ON c.id = ak.keyword_id
            WHERE ak.asset_id = new.asset_id), '')
        WHERE rowid = new.asset_id;
    END;
    CREATE TRIGGER asset_keywords_fts_del AFTER DELETE ON asset_keywords BEGIN
        UPDATE assets_fts SET keywords = COALESCE((SELECT group_concat(c.text, ' ')
            FROM asset_keywords ak JOIN keyword_chain c ON c.id = ak.keyword_id
            WHERE ak.asset_id = old.asset_id), '')
        WHERE rowid = old.asset_id;
    END;
    CREATE TRIGGER asset_keywords_fts_upd AFTER UPDATE ON asset_keywords
    WHEN old.asset_id IS NOT new.asset_id OR old.keyword_id IS NOT new.keyword_id BEGIN
        UPDATE assets_fts SET keywords = COALESCE((SELECT group_concat(c.text, ' ')
            FROM asset_keywords ak JOIN keyword_chain c ON c.id = ak.keyword_id
            WHERE ak.asset_id = assets_fts.rowid), '')
        WHERE rowid IN (old.asset_id, new.asset_id);
    END;
    -- Rinomina o spostamento: cambiano anche le foto dei discendenti.
    -- Prima le parole chiave toccate (poche righe), poi le loro foto con
    -- l'indice `asset_keywords_kw`: mai una lettura di tutti i collegamenti.
    CREATE TRIGGER keywords_fts_upd AFTER UPDATE OF name, parent_id ON keywords
    WHEN old.name IS NOT new.name OR old.parent_id IS NOT new.parent_id BEGIN
        UPDATE assets_fts SET keywords = COALESCE((SELECT group_concat(c.text, ' ')
            FROM asset_keywords ak JOIN keyword_chain c ON c.id = ak.keyword_id
            WHERE ak.asset_id = assets_fts.rowid), '')
        WHERE rowid IN (SELECT ak.asset_id FROM asset_keywords ak
            WHERE ak.keyword_id IN (SELECT c.id FROM keyword_chain c
                WHERE new.id IN (c.id, c.a1, c.a2, c.a3, c.a4, c.a5, c.a6, c.a7)));
    END;
    "#,
];

/// Indice della migrazione (in [`MIGRATIONS`]) dopo la quale i vettori dei
/// volti passano da f32 a f16 (v4).
const MIGRATION_F16: usize = 2;

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::tune(&conn, path, true)?;
        // Un catalogo creato da una versione più nuova di PhotoApp potrebbe
        // avere strutture che questa non conosce: va rifiutato prima di
        // toccarlo (nemmeno le tabelle di base o la modalità del journal).
        let has_meta = conn
            .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta'")?
            .exists([])?;
        if has_meta {
            let v: Option<i64> = conn
                .query_row(
                    "SELECT CAST(value AS INTEGER) FROM meta WHERE key='schema_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if v.is_some_and(|v| v > SCHEMA_VERSION) {
                return Err(crate::error::coded(
                    crate::error::ErrorKind::TooNew,
                    tr!(LibraryTooNew),
                ));
            }
        }
        let fresh = !conn
            .prepare("SELECT 1 FROM sqlite_master WHERE name='assets'")?
            .exists([])?;
        conn.execute_batch(SCHEMA)?;
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('schema_version', '1')",
            [],
        )?;
        // La versione deve essere un numero intero da 1 in su: altrimenti il
        // catalogo è rovinato (o manomesso) e le migrazioni non si fanno.
        let raw: rusqlite::types::Value = conn.query_row(
            "SELECT value FROM meta WHERE key='schema_version'",
            [],
            |r| r.get(0),
        )?;
        let version = schema_number(&raw).ok_or_else(|| anyhow::anyhow!(tr!(CatalogDamaged)))?;
        if version > SCHEMA_VERSION {
            return Err(crate::error::coded(
                crate::error::ErrorKind::TooNew,
                tr!(LibraryTooNew),
            ));
        }
        // Colonna aggiunta nella 0.1.0 prima che esistessero le migrazioni.
        let has_col = |c: &str| -> bool {
            conn.prepare("SELECT 1 FROM pragma_table_info('assets') WHERE name=?1")
                .and_then(|mut st| st.exists([c]))
                .unwrap_or(false)
        };
        if !has_col("adj_ver") {
            conn.execute_batch("ALTER TABLE assets ADD COLUMN adj_ver INTEGER NOT NULL DEFAULT 0")?;
        }
        if version < SCHEMA_VERSION {
            // Copia di sicurezza prima di toccare la struttura (non serve per
            // un catalogo appena creato, che è vuoto). Basta lo spazio per la
            // copia e poco più: su un disco quasi pieno la libreria deve
            // potersi aprire lo stesso (vedi `BackupKind::Migration`).
            if !fresh {
                backup_to_with(
                    &conn,
                    &backup_dir(path),
                    &format!("prima-della-v{SCHEMA_VERSION}"),
                    BackupKind::Migration,
                )?;
            }
            let db = Self::wrap(conn);
            // Tabelle temporanee e ordinamenti delle migrazioni (e della
            // compattazione) su file: su cataloghi grandi in memoria
            // occuperebbero centinaia di MB.
            {
                let _disk = db.temp_on_disk()?;
                db.atomic(|| {
                    for (i, sql) in MIGRATIONS.iter().enumerate().skip((version - 1) as usize) {
                        db.conn.execute_batch(sql)?;
                        if i == MIGRATION_F16 {
                            db.faces_to_f16()?;
                        }
                        db.conn.execute(
                            "UPDATE meta SET value=?1 WHERE key='schema_version'",
                            [(i as i64 + 2).to_string()],
                        )?;
                    }
                    Ok(())
                })?;
                // La migrazione riscrive molte righe (vettori dei volti più
                // corti, tabelle ricreate): le pagine restano mezze vuote senza
                // finire tra quelle libere. Una compattazione le recupera (~20%).
                // Facoltativa: su un disco quasi pieno può non riuscire, e la
                // migrazione è già confermata; il catalogo resta solo un po'
                // più grande.
                if !fresh {
                    // Il VACUUM in WAL passa tutto il catalogo nel WAL: si
                    // riporta subito nel file e il WAL torna vuoto.
                    // Separati: anche se il VACUUM non riesce (disco pieno), il
                    // WAL della migrazione torna nel file.
                    if let Err(e) = db.conn.execute_batch("VACUUM;") {
                        log::warn!("compattazione dopo la migrazione non riuscita: {e}");
                    }
                    if let Err(e) = db.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);") {
                        log::warn!("WAL dopo la migrazione non svuotato: {e}");
                    }
                }
            }
            db.ensure_library_id()?;
            return Ok(db);
        }
        let db = Self::wrap(conn);
        db.ensure_library_id()?;
        Ok(db)
    }

    /// Identificativo stabile della libreria (UUID v4 casuale), creato alla
    /// prima apertura: la copia di sicurezza lo usa per non scrivere mai
    /// nella destinazione di un'altra libreria.
    fn ensure_library_id(&self) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) SELECT 'library_id',
                lower(substr(h,1,8) || '-' || substr(h,9,4) || '-4' || substr(h,14,3) || '-'
                      || substr('89ab', 1 + (abs(random()) % 4), 1) || substr(h,18,3) || '-' || substr(h,21,12))
             FROM (SELECT hex(randomblob(16)) AS h)",
            [],
        )?;
        Ok(())
    }

    /// Nuovo identificativo della libreria: per una copia di sicurezza
    /// aperta come libreria, che da quel momento è una libreria a sé e la
    /// copia di sicurezza dell'originale non ci scrive più.
    pub fn reset_library_id(&self) -> Result<String> {
        // In una transazione: mai un catalogo rimasto senza identificativo.
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM meta WHERE key='library_id'", [])?;
        self.ensure_library_id()?;
        tx.commit()?;
        self.library_id()
    }

    /// Identificativo della libreria (vedi [`Db::ensure_library_id`]).
    pub fn library_id(&self) -> Result<String> {
        self.meta_get("library_id")?
            .ok_or_else(|| anyhow::anyhow!("library_id mancante"))
    }

    fn wrap(conn: Connection) -> Self {
        // macOS: i checkpoint del WAL (che rendono durevole il catalogo)
        // usano F_FULLFSYNC, che svuota anche la cache del disco (un fsync
        // semplice lì non lo fa). Se il disco non lo supporta (alcuni dischi
        // esterni o di rete) SQLite ripiega da solo su fsync.
        #[cfg(target_os = "macos")]
        if let Err(e) = conn.execute_batch("PRAGMA checkpoint_fullfsync = ON;") {
            log::warn!("checkpoint_fullfsync: {e}");
        }
        Self {
            conn,
            person_edits: std::cell::Cell::new(0),
        }
    }

    /// v4: vettori dei volti da f32 a f16 (metà spazio; la somiglianza
    /// cambia di millesimi, molto sotto la soglia del raggruppamento).
    fn faces_to_f16(&self) -> Result<()> {
        let rows: Vec<(i64, Vec<u8>)> = {
            let mut st = self.conn.prepare("SELECT id, embedding FROM faces")?;
            let v = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            v
        };
        let mut st = self
            .conn
            .prepare("UPDATE faces SET embedding=?2 WHERE id=?1")?;
        for (id, b) in rows {
            let v: Vec<f32> = b
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            st.execute(params![id, crate::faces::embedding_to_bytes(&v)])?;
        }
        Ok(())
    }

    /// Rende durevole tutto ciò che è stato confermato finora (fine di un
    /// import, prima di cancellare file dopo un'eliminazione definitiva): con
    /// `synchronous = NORMAL` i commit nel WAL non arrivano subito al disco.
    /// Checkpoint completo; se un lettore lo blocca, si sincronizza il WAL.
    pub fn make_durable(&self, db_path: &Path) -> Result<()> {
        let busy: i64 = self
            .conn
            .query_row("PRAGMA wal_checkpoint(FULL)", [], |r| r.get(0))?;
        if busy != 0 {
            let wal = db_path.with_file_name(format!(
                "{}-wal",
                db_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ));
            if wal.exists() {
                crate::store::full_sync_path(&wal)?;
            }
        }
        Ok(())
    }

    /// Compatta il catalogo se più di un quinto delle pagine è libero (dopo
    /// grandi eliminazioni o migrazioni). Da chiamare all'apertura, prima di
    /// ogni altra attività. Restituisce vero se ha compattato.
    pub fn vacuum_if_fragmented(&self) -> Result<bool> {
        let pages: i64 = self.conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        let free: i64 = self
            .conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        if pages < 64 || free * 5 <= pages {
            return Ok(false);
        }
        let _disk = self.temp_on_disk()?;
        self.conn
            .execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(true)
    }

    /// Dati temporanei di SQLite su file finché il valore restituito vive,
    /// poi di nuovo in memoria (vedi [`TempOnDisk`]).
    fn temp_on_disk(&self) -> Result<TempOnDisk<'_>> {
        self.conn.execute_batch("PRAGMA temp_store = FILE;")?;
        Ok(TempOnDisk(&self.conn))
    }

    /// Riporta tutto il WAL nel file principale e lo svuota; errore se un
    /// lettore lo impedisce (il file da solo non sarebbe completo).
    pub fn checkpoint_truncate(&self) -> Result<()> {
        let busy: i64 = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        anyhow::ensure!(busy == 0, tr!(LibraryBusy));
        Ok(())
    }

    /// Contatore usato dall'interfaccia per invalidare le immagini in cache
    /// (aggiunto agli URL `media://`).
    pub fn cache_gen(&self) -> Result<i64> {
        Ok(self
            .meta_get(CACHE_GEN)?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    /// Fa cambiare il contatore delle cache (eliminazioni definitive,
    /// ripristino di un backup, ricostruzione): almeno `at_least`.
    pub fn bump_cache_gen(&self, at_least: i64) -> Result<i64> {
        let v = self.cache_gen()?.max(at_least) + 1;
        self.meta_set(CACHE_GEN, &v.to_string())?;
        Ok(v)
    }

    /// Esegue un comando SQL qualsiasi (solo per i test e la diagnostica).
    #[doc(hidden)]
    pub fn execute_raw(&self, sql: &str) -> Result<usize> {
        Ok(self.conn.execute(sql, [])?)
    }

    /// Copia compatta e coerente del catalogo in `dest` (che non deve
    /// esistere). Funziona anche da una connessione di sola lettura.
    pub fn vacuum_into(&self, dest: &Path) -> Result<()> {
        self.conn
            .execute("VACUUM INTO ?1", [dest.to_string_lossy()])?;
        crate::store::full_sync_path(dest)?;
        Ok(())
    }

    /// Copia coerente del catalogo nella cartella dei backup (funziona anche
    /// da una connessione di sola lettura, mentre l'app lavora).
    pub fn backup(&self, db_path: &Path, label: &str) -> Result<std::path::PathBuf> {
        backup_to(&self.conn, &backup_dir(db_path), label)
    }

    /// Connessione di sola lettura (WAL permette letture in parallelo alla
    /// scrittura): griglia, dettagli e miniature non aspettano gli import.
    pub fn open_reader(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::tune(&conn, path, false)?;
        Ok(Self::wrap(conn))
    }

    /// Impostazioni di ogni connessione. La lettura via mmap è più veloce, ma
    /// se il disco viene scollegato mentre l'app lavora un accesso alla
    /// memoria mappata uccide il processo (SIGBUS): solo sul disco di sistema.
    /// Sugli altri volumi una cache delle pagine più grande compensa. Nota:
    /// anche senza mmap del catalogo SQLite mappa comunque il file `-shm`
    /// dell'indice del WAL (piccolo), quindi il rischio si riduce ma non
    /// sparisce del tutto. `writer`: la connessione di scrittura (vedi
    /// [`CACHE_KIB_OTHER`]).
    fn tune(conn: &Connection, path: &Path, writer: bool) -> Result<()> {
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let (mmap, cache) = match (crate::store::on_boot_volume(path), writer) {
            (true, true) => (MMAP_SIZE, CACHE_KIB_BOOT),
            (true, false) => (MMAP_SIZE, CACHE_KIB_READER),
            (false, true) => (0, CACHE_KIB_OTHER),
            (false, false) => (0, CACHE_KIB_READER),
        };
        conn.execute_batch(&format!(
            "PRAGMA temp_store = MEMORY; PRAGMA cache_size = -{cache}; PRAGMA mmap_size = {mmap};"
        ))?;
        Ok(())
    }

    /// Versione del formato scritta nel catalogo (`None` se non c'è).
    pub fn schema_version(&self) -> Result<Option<i64>> {
        let has_meta = self
            .conn
            .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta'")?
            .exists([])?;
        if !has_meta {
            return Ok(None);
        }
        Ok(self
            .conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Registra un blob. `written`: il file è appena stato scritto (anche al
    /// posto di uno mancante o rovinato): codec e dimensione su disco del
    /// catalogo vanno aggiornati, altrimenti si tiene la riga esistente.
    pub fn insert_blob(
        &self,
        hash: &str,
        codec: Codec,
        orig: u64,
        stored: u64,
        written: bool,
    ) -> Result<()> {
        let sql = if written {
            "INSERT INTO blobs(hash, codec, orig_size, stored_size) VALUES (?1,?2,?3,?4)
             ON CONFLICT(hash) DO UPDATE SET codec = excluded.codec, stored_size = excluded.stored_size"
        } else {
            "INSERT OR IGNORE INTO blobs(hash, codec, orig_size, stored_size) VALUES (?1,?2,?3,?4)"
        };
        self.conn.prepare_cached(sql)?.execute(params![
            hash,
            codec.as_str(),
            orig as i64,
            stored as i64
        ])?;
        if written {
            // Appena scritto (e verificato dopo): non è più rovinato.
            self.conn
                .prepare_cached("DELETE FROM damaged WHERE hash=?1")?
                .execute([hash])?;
        }
        Ok(())
    }

    /// Codec con cui il catalogo dice che il blob è salvato.
    pub fn blob_codec(&self, hash: &str) -> Result<Option<Codec>> {
        let c: Option<String> = self
            .conn
            .prepare_cached("SELECT codec FROM blobs WHERE hash=?1")?
            .query_row([hash], |r| r.get(0))
            .optional()?;
        c.map(|c| Codec::parse(&c)).transpose()
    }

    /// Codec e dimensione su disco di un blob, `None` se il catalogo non lo
    /// conosce più.
    pub fn blob_live(&self, hash: &str) -> Result<Option<(Codec, u64)>> {
        let r: Option<(String, i64)> = self
            .conn
            .prepare_cached("SELECT codec, stored_size FROM blobs WHERE hash=?1")?
            .query_row([hash], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        r.map(|(c, n)| Ok((Codec::parse(&c)?, n.max(0) as u64)))
            .transpose()
    }

    /// Il catalogo conosce questo blob? A differenza di `blob_codec` non
    /// legge il codec: un errore del catalogo resta un errore.
    pub fn blob_exists(&self, hash: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM blobs WHERE hash=?1)")?
            .query_row([hash], |r| r.get(0))?)
    }

    /// Il catalogo usa ancora questo contenuto: una riga in `blobs`, o un
    /// elemento che lo ha come originale o come modifica. Un file in
    /// `originals/` si cancella solo se è falso (vedi
    /// `Library::delete_blob_if_unreferenced`).
    pub fn blob_referenced(&self, hash: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM blobs WHERE hash=?1)
                     OR EXISTS (SELECT 1 FROM assets WHERE hash=?1)
                     OR EXISTS (SELECT 1 FROM assets WHERE edited_hash=?1)",
            )?
            .query_row([hash], |r| r.get(0))?)
    }

    /// Quanto il catalogo sa di un blob: codec, dimensione su disco e se
    /// l'ultima verifica l'ha trovato rovinato (vedi [`KnownBlob`]).
    pub fn blob_known(&self, hash: &str) -> Result<Option<KnownBlob>> {
        let row: Option<(String, i64, Option<String>)> = self
            .conn
            .prepare_cached(
                "SELECT b.codec, b.stored_size, d.kind FROM blobs b LEFT JOIN damaged d ON d.hash = b.hash WHERE b.hash=?1",
            )?
            .query_row([hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        row.map(|(c, size, kind)| {
            Ok(KnownBlob {
                codec: Codec::parse(&c)?,
                stored_size: size.max(0) as u64,
                damaged: kind.as_deref().map(Damage::parse_or_unreadable),
            })
        })
        .transpose()
    }

    /// Esito di una verifica: `bad` rovinati o illeggibili (da ricontrollare
    /// al prossimo import), `ok` verificati integri. Un blob nel frattempo
    /// uscito dal catalogo (eliminazione definitiva o import annullato
    /// durante la verifica) non si segna: restituisce questi hash, da
    /// togliere dal resoconto. Un originale già segnato rovinato resta
    /// rovinato anche se stavolta risulta solo illeggibile.
    pub fn record_verify(
        &self,
        bad: &[(String, Damage)],
        ok: &[String],
        now: i64,
    ) -> Result<Vec<String>> {
        self.atomic(|| {
            // Una sola istruzione per tutti gli integri (possono essere
            // centinaia di migliaia).
            self.conn.execute(
                "DELETE FROM damaged WHERE hash IN (SELECT value FROM json_each(?1))",
                [serde_json::to_string(ok)?],
            )?;
            let mut ins = self.conn.prepare_cached(
                "INSERT INTO damaged(hash, kind, found_at)
                   SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM blobs WHERE hash = ?1)
                 ON CONFLICT(hash) DO UPDATE SET
                   kind = CASE WHEN damaged.kind = 'corrupt' THEN 'corrupt' ELSE excluded.kind END,
                   found_at = excluded.found_at",
            )?;
            let mut vanished = Vec::new();
            for (h, kind) in bad {
                if ins.execute(params![h, kind.as_str(), now])? == 0 {
                    vanished.push(h.clone());
                }
            }
            Ok(vanished)
        })
    }

    /// Originali segnati dall'ultima verifica, con il tipo di danno (solo
    /// hash validi: vedi [`is_valid_hash`]).
    pub fn damaged_hashes(&self) -> Result<Vec<(String, Damage)>> {
        // Solo i blob ancora nel catalogo: un segno rimasto di un blob tolto
        // non conta.
        let mut st = self.conn.prepare(
            "SELECT d.hash, d.kind FROM damaged d JOIN blobs b ON b.hash = d.hash ORDER BY d.hash",
        )?;
        let v: Vec<(String, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(valid_only(v, "damaged", |(h, _)| h)
            .into_iter()
            .map(|(h, k)| (h, Damage::parse_or_unreadable(&k)))
            .collect())
    }

    /// Ricorda un originale da eliminare il cui file non si è potuto cancellare.
    pub fn add_pending_delete(&self, hash: &str) -> Result<()> {
        self.conn
            .prepare_cached("INSERT OR IGNORE INTO pending_deletes(hash) VALUES (?1)")?
            .execute([hash])?;
        Ok(())
    }

    /// Originali ancora da cancellare dal disco. Le righe con un hash non
    /// valido (catalogo manomesso o rovinato) si ignorano: mai un percorso
    /// fuori dall'archivio.
    pub fn pending_deletes(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT hash FROM pending_deletes")?;
        let v: Vec<String> = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(valid_only(v, "pending_deletes", |h| h))
    }

    pub fn remove_pending_delete(&self, hash: &str) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM pending_deletes WHERE hash=?1")?
            .execute([hash])?;
        Ok(())
    }

    /// Dopo il ripristino di un backup: le eliminazioni da riprovare
    /// registrate nel backup non valgono per il catalogo di adesso.
    pub fn clear_pending_deletes(&self) -> Result<()> {
        self.conn.execute("DELETE FROM pending_deletes", [])?;
        Ok(())
    }

    /// Dopo il ripristino di un backup: tutto ciò che è nel cestino riparte
    /// da adesso, così la pulizia automatica (30 giorni) non elimina subito gli
    /// originali di elementi cestinati molto prima della data del backup.
    pub fn refresh_trash_dates(&self, now: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE assets SET trashed_at=?1 WHERE trashed_at IS NOT NULL",
            [now],
        )?)
    }

    /// Hash dell'originale di un elemento.
    pub fn asset_hash(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT hash FROM assets WHERE id=?1")?
            .query_row([id], |r| r.get(0))
            .optional()?)
    }

    /// Toglie dal cestino un elemento che si sta reimportando (altrimenti la
    /// pulizia automatica lo eliminerebbe). Vero se era nel cestino.
    pub fn restore_from_trash(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "UPDATE assets SET trashed_at=NULL WHERE id=?1 AND trashed_at IS NOT NULL",
            )?
            .execute([id])?
            > 0)
    }

    /// Render modificata di Apple Foto: diventa una parte della foto (fuori
    /// dalla griglia) solo se nessun'altra sorgente l'ha importata come
    /// elemento a sé (es. lo stesso JPEG importato prima da una cartella).
    pub fn mark_render_component(&self, id: i64) -> Result<bool> {
        let standalone: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM source_map WHERE asset_id=?1
               AND NOT (source='applephotos' AND source_id LIKE '%#edit'))",
            [id],
            |r| r.get(0),
        )?;
        if standalone {
            return Ok(false);
        }
        self.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [id])?;
        Ok(true)
    }

    /// Id più alto mai assegnato a un elemento (anche se poi eliminato):
    /// gli elementi creati dopo averlo letto hanno tutti un id maggiore.
    pub fn last_asset_id(&self) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT MAX(COALESCE((SELECT MAX(id) FROM assets), 0),
               COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key='last_asset_id'), 0))",
            [],
            |r| r.get(0),
        )?)
    }

    /// Dimentica un elemento appena importato il cui originale non ha
    /// superato la verifica e non si è potuto riscrivere: elemento, sorgente
    /// (così un nuovo import lo riprova), blob, segni di danno e riferimenti,
    /// tutto insieme.
    ///
    /// Le sue parti (render modificata, clip Live della foto e della render,
    /// nello stesso ordine di `purge`) create da questo stesso import (id
    /// maggiore di `created_after`, letto con [`last_asset_id`](Self::last_asset_id)
    /// all'inizio dell'import) si tolgono anch'esse (le loro sorgenti con
    /// loro, così un nuovo import le riprende): senza l'elemento resterebbero
    /// invisibili per sempre. I loro file diventano orfani, recuperabili. Una
    /// parte che esisteva già prima (es. un video importato per conto suo e
    /// poi abbinato come Live) non si elimina: perde il legame con l'elemento
    /// tolto e torna un elemento a sé, se nessun altro la usa ancora come
    /// parte (clip Live o modifica). Si toccano solo le righe nate con questo
    /// import: se un elemento che c'era già usa lo stesso contenuto (come
    /// originale o come modifica), lui, il suo legame e il blob restano.
    /// Restituisce i volti eliminati con il loro vettore (ritagli e
    /// raggruppamento in memoria da aggiornare).
    pub fn forget_failed_import(&self, hash: &str, created_after: i64) -> Result<Vec<RemovedFace>> {
        self.atomic(|| {
            let c = &self.conn;
            // Gli id non si riusano (come per l'eliminazione definitiva).
            c.execute_batch(
                "INSERT INTO meta(key, value)
                   SELECT 'last_asset_id', MAX(COALESCE((SELECT MAX(id) FROM assets), 0),
                     COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key='last_asset_id'), 0))
                   ON CONFLICT(key) DO UPDATE SET value = excluded.value;
                 CREATE TEMP TABLE IF NOT EXISTS forget_parts(id INTEGER PRIMARY KEY);
                 DELETE FROM forget_parts;",
            )?;
            c.execute(
                "INSERT OR IGNORE INTO forget_parts
                   SELECT r.id FROM assets r JOIN assets a ON r.hash = a.edited_hash
                   WHERE a.hash = ?1 AND a.id > ?2 AND r.is_component = 1",
                params![hash, created_after],
            )?;
            c.execute(
                "INSERT OR IGNORE INTO forget_parts
                   SELECT live_video_id FROM assets
                   WHERE ((hash = ?1 AND id > ?2) OR id IN (SELECT id FROM forget_parts))
                     AND live_video_id IS NOT NULL",
                params![hash, created_after],
            )?;
            let parts: Vec<(i64, String)> = {
                let mut st = c.prepare(
                    "SELECT p.id, p.hash FROM assets p
                     WHERE p.id IN (SELECT id FROM forget_parts) AND p.hash != ?1",
                )?;
                let v = st
                    .query_map([hash], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                v
            };
            c.execute("DELETE FROM forget_parts", [])?;
            // Volti dell'elemento e delle parti nuove (tolti con loro).
            let mut faces: Vec<RemovedFace> = {
                let mut st = c.prepare(
                    "SELECT id, embedding, person_id FROM faces
                     WHERE asset_id IN (SELECT id FROM assets WHERE hash=?1 AND id > ?2)",
                )?;
                let v = st
                    .query_map(params![hash, created_after], removed_face)?
                    .collect::<rusqlite::Result<_>>()?;
                v
            };
            // Solo le righe nate con questo import (id oltre `created_after`):
            // un elemento che c'era già e usa lo stesso contenuto (come
            // originale o come modifica) resta com'è, legame compreso.
            c.execute("UPDATE assets SET live_video_id=NULL WHERE live_video_id IN (SELECT id FROM assets WHERE hash=?1 AND id > ?2)", params![hash, created_after])?;
            c.execute("UPDATE assets SET edited_hash=NULL, edited_ext=NULL WHERE edited_hash=?1 AND id > ?2", params![hash, created_after])?;
            c.execute("DELETE FROM assets WHERE hash=?1 AND id > ?2", params![hash, created_after])?;
            // Blob e segno di danno si tolgono solo se nessun elemento rimasto
            // usa ancora quel contenuto: altrimenti il blob resta registrato
            // (e il suo file non si elimina, vedi `Library::delete_blob_if_unreferenced`).
            let used: bool = c
                .prepare_cached("SELECT 1 FROM assets WHERE hash=?1 OR edited_hash=?1")?
                .exists([hash])?;
            if !used {
                c.execute("DELETE FROM blobs WHERE hash=?1", [hash])?;
                c.execute("DELETE FROM damaged WHERE hash=?1", [hash])?;
            }
            // Prima si tolgono tutte le parti nuove, poi si rivedono quelle
            // che esistevano già: una parte già presente usata da una parte
            // nuova (es. il video Live di un render nuovo) torna visibile
            // solo dopo che quella è stata tolta, qualunque sia l'ordine.
            let (old_parts, new_parts): (Vec<_>, Vec<_>) =
                parts.into_iter().partition(|(id, _)| *id <= created_after);
            for (id, h) in new_parts {
                {
                    let mut st = c.prepare_cached("SELECT id, embedding, person_id FROM faces WHERE asset_id=?1")?;
                    let v = st.query_map([id], removed_face)?.collect::<rusqlite::Result<Vec<_>>>()?;
                    faces.extend(v);
                }
                c.execute("UPDATE assets SET live_video_id=NULL WHERE live_video_id=?1", [id])?;
                c.execute("DELETE FROM assets WHERE id=?1", [id])?;
                let used: bool = c.prepare("SELECT 1 FROM assets WHERE hash=?1 OR edited_hash=?1")?.exists([&h])?;
                if !used {
                    c.execute("DELETE FROM blobs WHERE hash=?1", [&h])?;
                    c.execute("DELETE FROM damaged WHERE hash=?1", [&h])?;
                }
            }
            for (id, h) in old_parts {
                // Esisteva già: resta, con i suoi legami con altri elementi
                // già presenti (es. il video Live di una foto usata come
                // modifica). Torna visibile solo se nessun altro la usa come
                // parte.
                c.execute(
                    "UPDATE assets SET is_component=0 WHERE id=?1
                       AND NOT EXISTS (SELECT 1 FROM assets WHERE live_video_id=?1)
                       AND NOT EXISTS (SELECT 1 FROM assets WHERE edited_hash=?2)",
                    params![id, h],
                )?;
            }
            Ok(faces)
        })
    }

    pub fn asset_id_by_hash(&self, hash: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT id FROM assets WHERE hash=?1", [hash], |r| r.get(0))
            .optional()?)
    }

    /// Inserisce l'asset; se lo stesso contenuto esiste già restituisce l'id esistente.
    pub fn insert_asset(&self, a: &NewAsset, now: i64) -> Result<(i64, bool)> {
        if let Some(id) = self.asset_id_by_hash(&a.hash)? {
            return Ok((id, false));
        }
        // Gli id non vanno mai riusati dopo un'eliminazione definitiva: URL
        // delle miniature (in cache per sempre) e copie di lavoro sono per id.
        self.conn.execute(
            "INSERT INTO assets(id, hash, kind, filename, ext, width, height, orientation, taken_at,
               tz_offset, lat, lon, make, model, lens, duration_ms, favorite, hidden,
               imported_at, title, caption, iso, exposure, fnumber, focal, screenshot, exif_read)
             VALUES (MAX(COALESCE((SELECT MAX(id) FROM assets), 0),
                         COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key='last_asset_id'), 0)) + 1,
                     ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,
                     ?21,?22,?23,?24,?25,1)",
            params![
                a.hash, a.kind, a.filename, a.ext, a.width, a.height, a.orientation, a.taken_at,
                a.tz_offset, a.lat, a.lon, a.make, a.model, a.lens,
                a.duration_ms.map(|d| d as i64), a.favorite, a.hidden, now, a.title, a.caption,
                a.iso, a.exposure, a.fnumber, a.focal, a.screenshot
            ],
        )?;
        Ok((self.conn.last_insert_rowid(), true))
    }

    /// Nome del file di un elemento che usa questo blob (originale o
    /// modifica), da mostrare all'utente; l'inizio dell'hash se nessuno lo usa.
    pub fn name_for_hash(&self, hash: &str) -> Result<String> {
        // Per caratteri: un hash non valido (catalogo rovinato) può non
        // essere ASCII.
        let name: Option<String> = self
            .conn
            .prepare_cached("SELECT filename FROM assets WHERE hash=?1 OR edited_hash=?1 ORDER BY is_component LIMIT 1")?
            .query_row([hash], |r| r.get(0))
            .optional()?;
        Ok(name.unwrap_or_else(|| hash.chars().take(12).collect()))
    }

    /// Nomi degli album (non cartelle) che contengono l'elemento.
    pub fn albums_of(&self, id: i64) -> Result<Vec<String>> {
        let mut st = self.conn.prepare_cached(
            "SELECT al.name FROM album_assets aa JOIN albums al ON al.id = aa.album_id
             WHERE aa.asset_id = ?1 AND al.is_folder = 0 ORDER BY al.name COLLATE NOCASE",
        )?;
        let v = st
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Durata di un video, se nota.
    pub fn duration_ms(&self, id: i64) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row("SELECT duration_ms FROM assets WHERE id=?1", [id], |r| {
                r.get::<_, Option<i64>>(0)
            })
            .optional()?
            .flatten()
            .map(|d| d.max(0) as u64))
    }

    /// Clip Live collegata a un elemento, se c'è.
    pub fn live_video_id(&self, id: i64) -> Result<Option<i64>> {
        Ok(self
            .conn
            .prepare_cached("SELECT live_video_id FROM assets WHERE id=?1")?
            .query_row([id], |r| r.get::<_, Option<i64>>(0))
            .optional()?
            .flatten())
    }

    /// Data di scatto registrata nel catalogo.
    pub fn taken_at(&self, id: i64) -> Result<Option<i64>> {
        Ok(self
            .conn
            .prepare_cached("SELECT taken_at FROM assets WHERE id=?1")?
            .query_row([id], |r| r.get(0))
            .optional()?)
    }

    pub fn link_live(&self, photo_id: i64, video_id: i64) -> Result<()> {
        self.atomic(|| {
            self.conn.execute(
                "UPDATE assets SET live_video_id=?2 WHERE id=?1",
                params![photo_id, video_id],
            )?;
            self.conn.execute(
                "UPDATE assets SET is_component=1 WHERE id=?1",
                params![video_id],
            )?;
            Ok(())
        })
    }

    /// Elementi scelti per id (es. un gruppo sulla mappa), dal più recente.
    pub fn grid_ids(&self, ids: &[i64]) -> Result<Vec<GridItem>> {
        let json = serde_json::to_string(ids)?;
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {GRID_COLS} FROM assets a JOIN json_each(?1) j ON j.value = a.id
             WHERE a.trashed_at IS NULL ORDER BY a.taken_at DESC, a.id DESC"
        ))?;
        let rows = stmt
            .query_map([json], grid_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Tutti i blob con il loro codec (per la verifica di integrità). Solo
    /// hash validi (vedi [`is_valid_hash`]): gli altri si segnalano nel
    /// registro e non diventano mai percorsi.
    pub fn blobs(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare("SELECT hash, codec FROM blobs")?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(valid_only(rows, "blobs", |(h, _)| h))
    }

    pub fn set_edited(&self, asset_id: i64, edited_hash: &str, ext: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE assets SET edited_hash=?2, edited_ext=?3 WHERE id=?1",
            params![asset_id, edited_hash, ext],
        )?;
        Ok(())
    }

    pub fn map_source(&self, source: &str, source_id: &str, asset_id: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO source_map(source, source_id, asset_id) VALUES (?1,?2,?3)",
            params![source, source_id, asset_id],
        )?;
        Ok(())
    }

    /// Vero se l'elemento di quella sorgente è stato eliminato definitivamente.
    pub fn is_tombstoned(&self, source: &str, source_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM tombstones WHERE source=?1 AND source_id=?2")?
            .exists(params![source, source_id])?)
    }

    /// Elementi nel cestino (tutti, o solo quelli eliminati prima di `before`).
    pub fn trashed_ids(&self, before: Option<i64>) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id FROM assets WHERE trashed_at IS NOT NULL AND (?1 IS NULL OR trashed_at < ?1)",
        )?;
        let rows = stmt
            .query_map([before], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Elimina definitivamente dal catalogo gli elementi indicati **che sono
    /// nel cestino** (gli altri vengono ignorati), con le loro parti (video
    /// Live, versione modificata importata). Restituisce gli id eliminati, i
    /// blob rimasti senza riferimenti (con la dimensione su disco) e i volti
    /// eliminati: i file vanno poi cancellati dal chiamante.
    pub fn purge(&self, ids: &[i64]) -> Result<Purged> {
        self.atomic(|| {
            let ids_json = serde_json::to_string(ids)?;
            let c = &self.conn;
            c.execute_batch("CREATE TEMP TABLE IF NOT EXISTS purge_ids(id INTEGER PRIMARY KEY); DELETE FROM purge_ids;")?;
            c.execute(
                "INSERT OR IGNORE INTO purge_ids SELECT a.id FROM json_each(?1) j
                   JOIN assets a ON a.id = j.value WHERE a.trashed_at IS NOT NULL",
                [&ids_json],
            )?;
            let purged: Vec<i64> = {
                let mut st = c.prepare("SELECT id FROM purge_ids")?;
                let v = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                v
            };
            // Parti collegate: render modificate, poi le clip Live di tutto
            // (anche quella di una render, il video Live modificato).
            c.execute_batch(
                "INSERT OR IGNORE INTO purge_ids
                   SELECT r.id FROM assets r JOIN assets a ON r.hash = a.edited_hash
                   WHERE a.id IN (SELECT id FROM purge_ids) AND r.is_component = 1;
                 INSERT OR IGNORE INTO purge_ids
                   SELECT live_video_id FROM assets WHERE id IN (SELECT id FROM purge_ids) AND live_video_id IS NOT NULL;",
            )?;
            let hashes: Vec<String> = {
                let mut st = c.prepare(
                    "SELECT hash FROM assets WHERE id IN (SELECT id FROM purge_ids)
                     UNION SELECT edited_hash FROM assets WHERE id IN (SELECT id FROM purge_ids) AND edited_hash IS NOT NULL",
                )?;
                let v = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                v
            };
            let faces: Vec<RemovedFace> = {
                let mut st = c.prepare("SELECT id, embedding, person_id FROM faces WHERE asset_id IN (SELECT id FROM purge_ids)")?;
                let v = st.query_map([], removed_face)?.collect::<rusqlite::Result<_>>()?;
                v
            };
            c.execute_batch(
                "INSERT OR IGNORE INTO tombstones SELECT source, source_id FROM source_map
                   WHERE asset_id IN (SELECT id FROM purge_ids) AND source = 'applephotos';
                 INSERT INTO meta(key, value)
                   SELECT 'last_asset_id', MAX(COALESCE((SELECT MAX(id) FROM assets), 0),
                     COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key='last_asset_id'), 0))
                   ON CONFLICT(key) DO UPDATE SET value = excluded.value;
                 UPDATE assets SET live_video_id = NULL WHERE live_video_id IN (SELECT id FROM purge_ids);
                 DELETE FROM assets WHERE id IN (SELECT id FROM purge_ids);
                 DELETE FROM purge_ids;",
            )?;
            // Blob non più usati da nessun elemento (né come originale né come modifica).
            let mut freed = Vec::new();
            for h in hashes {
                let used: bool = c
                    .prepare_cached("SELECT 1 FROM assets WHERE hash=?1 OR edited_hash=?1")?
                    .exists([&h])?;
                if used {
                    continue;
                }
                let size: Option<i64> = c
                    .query_row("DELETE FROM blobs WHERE hash=?1 RETURNING stored_size", [&h], |r| r.get(0))
                    .optional()?;
                c.execute("DELETE FROM damaged WHERE hash=?1", [&h])?;
                if let Some(sz) = size {
                    freed.push((h, sz as u64));
                }
            }
            Ok(Purged { ids: purged, freed, faces })
        })
    }

    pub fn source_asset(&self, source: &str, source_id: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT asset_id FROM source_map WHERE source=?1 AND source_id=?2",
                params![source, source_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn grid(&self, filter: Filter) -> Result<Vec<GridItem>> {
        let base = format!("SELECT {GRID_COLS} FROM assets a");
        let (sql, arg): (String, Option<i64>) = match filter {
            Filter::All => (format!("{base} WHERE a.trashed_at IS NULL AND a.hidden=0 AND a.is_component=0 ORDER BY a.taken_at DESC, a.id DESC"), None),
            Filter::Favorites => (format!("{base} WHERE a.trashed_at IS NULL AND a.hidden=0 AND a.favorite=1 AND a.is_component=0 ORDER BY a.taken_at DESC, a.id DESC"), None),
            Filter::Videos => (format!("{base} WHERE a.trashed_at IS NULL AND a.hidden=0 AND a.kind='video' AND a.is_component=0 ORDER BY a.taken_at DESC, a.id DESC"), None),
            Filter::Raw => (format!("{base} WHERE a.trashed_at IS NULL AND a.hidden=0 AND a.kind='raw' ORDER BY a.taken_at DESC, a.id DESC"), None),
            Filter::Hidden => (format!("{base} WHERE a.trashed_at IS NULL AND a.hidden=1 ORDER BY a.taken_at DESC, a.id DESC"), None),
            Filter::Screenshots => (format!("{base} WHERE a.trashed_at IS NULL AND a.hidden=0 AND a.screenshot=1 ORDER BY a.taken_at DESC, a.id DESC"), None),
            Filter::Trash => (format!("{base} WHERE a.trashed_at IS NOT NULL ORDER BY a.trashed_at DESC"), None),
            Filter::Album(id) => {
                let order = match self.album_sort(id)? {
                    AlbumSort::Oldest => "a.taken_at ASC, a.id ASC",
                    AlbumSort::Manual => "aa.position ASC, a.id ASC",
                    AlbumSort::Newest => "a.taken_at DESC, a.id DESC",
                };
                (format!("{base} JOIN album_assets aa ON aa.asset_id=a.id WHERE aa.album_id=?1 AND a.trashed_at IS NULL AND a.hidden=0 ORDER BY {order}"), Some(id))
            }
            Filter::Person(id) => (
                format!("{base} WHERE a.id IN (SELECT asset_id FROM faces WHERE person_id=?1) AND a.trashed_at IS NULL AND a.hidden=0 ORDER BY a.taken_at DESC, a.id DESC"),
                Some(id),
            ),
        };
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = match arg {
            Some(id) => stmt
                .query_map([id], grid_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => stmt
                .query_map([], grid_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(rows)
    }

    /// Ricerca libera. Ogni parola deve corrispondere (AND): un anno ("2023"),
    /// un mese ("agosto"), un tipo ("video", "raw", "screenshot", "preferiti"),
    /// oppure testo cercato all'inizio delle parole di nome file, titolo,
    /// didascalia, fotocamera/obiettivo e nome degli album.
    pub fn search(&self, query: &str) -> Result<Vec<GridItem>> {
        let mut sql = format!(
            "SELECT {GRID_COLS} FROM assets a
             WHERE a.trashed_at IS NULL AND a.hidden=0 AND a.is_component=0"
        );
        let mut args: Vec<rusqlite::types::Value> = vec![];
        let mut any = false;
        for word in query.split_whitespace() {
            let w = word.to_lowercase();
            let w = w.trim_matches(|c: char| !c.is_alphanumeric());
            if w.is_empty() {
                continue;
            }
            any = true;
            if let Some(month) = month_number(w) {
                sql.push_str(" AND CAST(strftime('%m', a.taken_at, 'unixepoch') AS INTEGER) = ?");
                args.push((month as i64).into());
                continue;
            }
            if w.len() == 4
                && w.chars().all(|c| c.is_ascii_digit())
                && (1826..=2200).contains(&w.parse::<i32>().unwrap_or(0))
            {
                sql.push_str(" AND strftime('%Y', a.taken_at, 'unixepoch') = ?");
                args.push(w.to_string().into());
                continue;
            }
            let kind = match w {
                "video" | "filmati" | "filmato" | "videos" | "vidéo" | "vidéos" | "vídeo"
                | "vídeos" | "відео" | "видео" => Some(" AND a.kind = 'video'"),
                "raw" => Some(" AND a.kind = 'raw'"),
                "screenshot" | "schermate" | "schermata" | "screenshots" | "скриншоти"
                | "скриншоты" => Some(" AND a.screenshot = 1"),
                "preferiti" | "preferita" | "preferite" | "preferito" | "favorites"
                | "favourites" | "favoris" | "favoriten" | "favoritos" | "обрані" | "избранное"
                | "избранные" => Some(" AND a.favorite = 1"),
                "live" => Some(" AND a.live_video_id IS NOT NULL"),
                _ => None,
            };
            if let Some(k) = kind {
                sql.push_str(k);
                continue;
            }
            // Prefisso FTS (la parola tra virgolette: niente sintassi FTS dall'utente).
            sql.push_str(
                " AND (a.id IN (SELECT rowid FROM assets_fts WHERE assets_fts MATCH ?)
                   OR a.id IN (SELECT aa.asset_id FROM album_assets aa JOIN albums al ON al.id = aa.album_id
                               WHERE al.name LIKE ? ESCAPE '\\')
                   OR a.id IN (SELECT f.asset_id FROM faces f JOIN persons p ON p.id = f.person_id
                               WHERE p.name LIKE ? ESCAPE '\\'))",
            );
            args.push(format!("\"{}\"*", w.replace('"', "")).into());
            let like = w
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            args.push(format!("%{like}%").into());
            args.push(format!("{like}%").into());
        }
        if !any {
            return Ok(vec![]);
        }
        sql.push_str(" ORDER BY a.taken_at DESC, a.id DESC LIMIT 20000");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), grid_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn map_points(&self) -> Result<Vec<MapPoint>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, lat, lon FROM assets WHERE lat IS NOT NULL AND trashed_at IS NULL
             AND hidden=0 AND is_component=0",
        )?;
        let rows = stmt
            .query_map([], |r| Ok(MapPoint(r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn asset(&self, id: i64) -> Result<Option<AssetDetail>> {
        let d = self
            .conn
            .query_row(
                "SELECT a.id, a.hash, a.kind, a.filename, a.ext, a.width, a.height, a.taken_at,
                        a.lat, a.lon, a.make, a.model, a.lens, a.duration_ms, a.favorite,
                        b.codec, b.orig_size, b.stored_size, a.live_video_id, a.edited_hash,
                        a.adjustments, a.edited_ext, a.orientation, a.tz_offset, a.title, a.caption,
                        a.hidden, a.screenshot, a.iso, a.exposure, a.fnumber, a.focal, a.exif_read,
                        a.use_original
                 FROM assets a JOIN blobs b ON b.hash=a.hash WHERE a.id=?1",
                [id],
                |r| {
                    Ok(AssetDetail {
                        id: r.get(0)?,
                        hash: r.get(1)?,
                        kind: r.get(2)?,
                        filename: r.get(3)?,
                        ext: r.get(4)?,
                        width: r.get(5)?,
                        height: r.get(6)?,
                        taken_at: r.get(7)?,
                        lat: r.get(8)?,
                        lon: r.get(9)?,
                        make: r.get(10)?,
                        model: r.get(11)?,
                        lens: r.get(12)?,
                        duration_ms: r.get::<_, Option<i64>>(13)?.map(|v| v as u64),
                        favorite: r.get(14)?,
                        codec: r.get(15)?,
                        orig_size: r.get::<_, i64>(16)? as u64,
                        stored_size: r.get::<_, i64>(17)? as u64,
                        live_video_id: r.get(18)?,
                        edited_hash: r.get(19)?,
                        adjustments: r.get(20)?,
                        edited_ext: r.get(21)?,
                        orientation: r.get(22)?,
                        tz_offset: r.get(23)?,
                        title: r.get(24)?,
                        caption: r.get(25)?,
                        hidden: r.get(26)?,
                        screenshot: r.get(27)?,
                        shot: ShotInfo {
                            iso: r.get(28)?,
                            exposure: r.get(29)?,
                            fnumber: r.get(30)?,
                            focal: r.get(31)?,
                        },
                        exif_read: r.get(32)?,
                        has_apple_edit: false,
                    })
                    .map(|mut d: AssetDetail| {
                        // Versione modificata in Apple Foto messa da parte: per
                        // tutto il resto dell'app si vede l'originale.
                        d.has_apple_edit = d.edited_hash.is_some();
                        if r.get::<_, bool>(33).unwrap_or(false) {
                            d.edited_hash = None;
                            d.edited_ext = None;
                        }
                        d
                    })
                },
            )
            .optional()?;
        Ok(d)
    }

    /// Esegue `f` in modo atomico: tutto o niente. Usa un SAVEPOINT, quindi
    /// funziona anche dentro un'altra transazione, e in caso di errore annulla
    /// senza lasciare la connessione condivisa a metà di una transazione.
    pub fn atomic<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.conn.execute_batch("SAVEPOINT atomic")?;
        match f() {
            Ok(v) => {
                self.conn.execute_batch("RELEASE atomic")?;
                Ok(v)
            }
            Err(e) => {
                if let Err(rb) = self
                    .conn
                    .execute_batch("ROLLBACK TO atomic; RELEASE atomic")
                {
                    log::warn!("annullamento della transazione non riuscito: {rb} (dopo: {e:#})");
                }
                Err(e)
            }
        }
    }

    fn update_each(
        &self,
        sql: &str,
        ids: &[i64],
        f: impl Fn(&mut rusqlite::CachedStatement, i64) -> rusqlite::Result<usize>,
    ) -> Result<()> {
        self.atomic(|| {
            let mut stmt = self.conn.prepare_cached(sql)?;
            for &id in ids {
                f(&mut stmt, id)?;
            }
            Ok(())
        })
    }

    pub fn set_favorite(&self, ids: &[i64], fav: bool) -> Result<()> {
        self.update_each(
            "UPDATE assets SET favorite=?2 WHERE id=?1",
            ids,
            |st, id| st.execute(params![id, fav]),
        )
    }

    pub fn set_hidden(&self, ids: &[i64], hidden: bool) -> Result<()> {
        self.update_each("UPDATE assets SET hidden=?2 WHERE id=?1", ids, |st, id| {
            st.execute(params![id, hidden])
        })
    }

    pub fn trash(&self, ids: &[i64], now: Option<i64>) -> Result<()> {
        self.update_each(
            "UPDATE assets SET trashed_at=?2 WHERE id=?1",
            ids,
            |st, id| st.execute(params![id, now]),
        )
    }

    pub fn set_adjustments(&self, id: i64, json: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE assets SET adjustments=?2, adj_ver=adj_ver+1 WHERE id=?1",
            params![id, json],
        )?;
        Ok(())
    }

    /// Regolazioni salvate, la loro versione e se l'elemento è nel cestino;
    /// `None` se l'elemento non c'è.
    pub fn adjustments_state(&self, id: i64) -> Result<Option<(Option<String>, i64, bool)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT adjustments, adj_ver, trashed_at IS NOT NULL FROM assets WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    /// Salva le regolazioni solo se nel frattempo nessuno le ha cambiate
    /// (stessa versione `ver`); falso se sono cambiate.
    pub fn set_adjustments_if(&self, id: i64, json: &str, ver: i64) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE assets SET adjustments=?2, adj_ver=adj_ver+1 WHERE id=?1 AND adj_ver=?3",
            params![id, json, ver],
        )?;
        Ok(n == 1)
    }

    pub fn set_location(&self, ids: &[i64], lat: Option<f64>, lon: Option<f64>) -> Result<()> {
        // Entrambe le coordinate o nessuna, e solo valori veri sulla Terra:
        // una mezza posizione o un NaN non devono finire nel catalogo.
        let valid = match (lat, lon) {
            (None, None) => true,
            (Some(la), Some(lo)) => (-90.0..=90.0).contains(&la) && (-180.0..=180.0).contains(&lo),
            _ => false,
        };
        if !valid {
            anyhow::bail!(tr!(LocationInvalid));
        }
        self.update_each(
            "UPDATE assets SET lat=?2, lon=?3 WHERE id=?1",
            ids,
            |st, id| st.execute(params![id, lat, lon]),
        )
    }

    /// Titolo e didascalia (vuoti = nessuno).
    pub fn set_text(&self, id: i64, title: Option<&str>, caption: Option<&str>) -> Result<()> {
        let clean = |s: Option<&str>| {
            s.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        self.conn.execute(
            "UPDATE assets SET title=?2, caption=?3 WHERE id=?1",
            params![id, clean(title), clean(caption)],
        )?;
        Ok(())
    }

    /// Sposta la data di scatto: a un valore preciso (un elemento) oppure di
    /// `shift` secondi (più elementi, es. fotocamera con l'ora sbagliata).
    pub fn set_taken_at(&self, ids: &[i64], at: Option<i64>, shift: i64) -> Result<()> {
        match at {
            Some(t) => self.update_each(
                "UPDATE assets SET taken_at=?2 WHERE id=?1",
                ids,
                |st, id| st.execute(params![id, t]),
            ),
            None => self.update_each(
                "UPDATE assets SET taken_at=taken_at+?2 WHERE id=?1",
                ids,
                |st, id| st.execute(params![id, shift]),
            ),
        }
    }

    pub fn set_screenshot(&self, ids: &[i64], value: bool) -> Result<()> {
        self.update_each(
            "UPDATE assets SET screenshot=?2 WHERE id=?1",
            ids,
            |st, id| st.execute(params![id, value]),
        )
    }

    /// Salva i dati di scatto letti a posteriori dal file.
    pub fn set_shot_info(&self, id: i64, s: &ShotInfo) -> Result<()> {
        self.conn.execute(
            "UPDATE assets SET iso=?2, exposure=?3, fnumber=?4, focal=?5, exif_read=1 WHERE id=?1",
            params![id, s.iso, s.exposure, s.fnumber, s.focal],
        )?;
        Ok(())
    }

    // ---- Album ----

    pub fn create_album(
        &self,
        name: &str,
        parent: Option<i64>,
        is_folder: bool,
        now: i64,
        source_uuid: Option<&str>,
    ) -> Result<i64> {
        if let Some(uuid) = source_uuid {
            if let Some(id) = self
                .conn
                .query_row("SELECT id FROM albums WHERE source_uuid=?1", [uuid], |r| {
                    r.get(0)
                })
                .optional()?
            {
                return Ok(id);
            }
        }
        self.conn.execute(
            "INSERT INTO albums(name, parent_id, is_folder, created_at, source_uuid) VALUES (?1,?2,?3,?4,?5)",
            params![name, parent, is_folder, now, source_uuid],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn rename_album(&self, id: i64, name: &str) -> Result<()> {
        self.conn
            .execute("UPDATE albums SET name=?2 WHERE id=?1", params![id, name])?;
        Ok(())
    }

    pub fn delete_album(&self, id: i64) -> Result<()> {
        // Elimina solo l'album: le foto restano nella libreria. Il contenuto
        // di una cartella sale di un livello invece di sparire con lei.
        self.atomic(|| {
            self.conn.execute(
                "UPDATE albums SET parent_id=(SELECT parent_id FROM albums WHERE id=?1) WHERE parent_id=?1",
                [id],
            )?;
            self.conn.execute("DELETE FROM albums WHERE id=?1", [id])?;
            Ok(())
        })
    }

    /// Sposta un album o una cartella dentro una cartella (`None` = primo livello).
    pub fn move_album(&self, id: i64, parent: Option<i64>) -> Result<()> {
        if let Some(p) = parent {
            // La destinazione deve essere una cartella e non stare dentro l'album stesso.
            let ok: bool = self.conn.query_row(
                "WITH RECURSIVE up(id) AS (SELECT ?2 UNION SELECT al.parent_id FROM albums al JOIN up ON al.id = up.id WHERE al.parent_id IS NOT NULL)
                 SELECT (SELECT is_folder FROM albums WHERE id=?2) = 1 AND NOT EXISTS (SELECT 1 FROM up WHERE id = ?1)",
                params![id, p],
                |r| r.get(0),
            )?;
            anyhow::ensure!(ok, tr!(CannotMoveHere));
        }
        self.conn.execute(
            "UPDATE albums SET parent_id=?2 WHERE id=?1",
            params![id, parent],
        )?;
        Ok(())
    }

    pub fn album_sort(&self, album: i64) -> Result<AlbumSort> {
        let v: Option<i64> = self
            .conn
            .query_row("SELECT sort FROM albums WHERE id=?1", [album], |r| r.get(0))
            .optional()?;
        Ok(AlbumSort::from_i64(v.unwrap_or(0)))
    }

    pub fn set_album_sort(&self, album: i64, sort: AlbumSort) -> Result<()> {
        self.conn.execute(
            "UPDATE albums SET sort=?2 WHERE id=?1",
            params![album, sort.to_i64()],
        )?;
        Ok(())
    }

    /// Ordine personalizzato: sposta gli elementi (nell'ordine dato) prima di
    /// `before`, o in fondo se `None`. Passa l'album all'ordine personalizzato.
    pub fn reorder_album(&self, album: i64, ids: &[i64], before: Option<i64>) -> Result<()> {
        self.atomic(|| {
            let mut cur: Vec<i64> = {
                let mut st = self.conn.prepare(
                    "SELECT aa.asset_id FROM album_assets aa JOIN assets a ON a.id=aa.asset_id
                     WHERE aa.album_id=?1 ORDER BY aa.position, a.id",
                )?;
                let v = st
                    .query_map([album], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<i64>>>()?;
                v
            };
            // Se l'album era ordinato per data, si parte dall'ordine che l'utente vede.
            let sort = self.album_sort(album)?;
            if sort != AlbumSort::Manual {
                let shown: Vec<i64> = self
                    .grid(Filter::Album(album))?
                    .iter()
                    .map(|g| g.0)
                    .collect();
                let set: std::collections::HashSet<i64> = shown.iter().copied().collect();
                cur.retain(|x| !set.contains(x));
                let mut v = shown;
                v.extend(cur);
                cur = v;
            }
            let moving: std::collections::HashSet<i64> = ids.iter().copied().collect();
            cur.retain(|x| !moving.contains(x));
            let at = before
                .and_then(|b| cur.iter().position(|&x| x == b))
                .unwrap_or(cur.len());
            let tail = cur.split_off(at);
            cur.extend(ids.iter().copied().filter(|id| !tail.contains(id)));
            cur.extend(tail);
            let mut st = self
                .conn
                .prepare("UPDATE album_assets SET position=?3 WHERE album_id=?1 AND asset_id=?2")?;
            for (i, id) in cur.iter().enumerate() {
                st.execute(params![album, id, i as i64])?;
            }
            self.set_album_sort(album, AlbumSort::Manual)
        })
    }

    pub fn set_album_cover(&self, album: i64, asset: Option<i64>) -> Result<()> {
        self.conn.execute(
            "UPDATE albums SET cover_id=?2 WHERE id=?1",
            params![album, asset],
        )?;
        Ok(())
    }

    /// Mostra l'originale invece della versione modificata in Apple Foto (o viceversa).
    pub fn set_use_original(&self, id: i64, value: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE assets SET use_original=?2, adj_ver=adj_ver+1 WHERE id=?1",
            params![id, value],
        )?;
        Ok(())
    }

    pub fn add_to_album(&self, album: i64, ids: &[i64]) -> Result<()> {
        self.atomic(|| self.add_to_album_inner(album, ids))
    }

    fn add_to_album_inner(&self, album: i64, ids: &[i64]) -> Result<()> {
        let next: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position),0)+1 FROM album_assets WHERE album_id=?1",
            [album],
            |r| r.get(0),
        )?;
        let mut stmt = self.conn.prepare_cached(
            "INSERT OR IGNORE INTO album_assets(album_id, asset_id, position) VALUES (?1,?2,?3)",
        )?;
        for (i, id) in ids.iter().enumerate() {
            stmt.execute(params![album, id, next + i as i64])?;
        }
        Ok(())
    }

    pub fn remove_from_album(&self, album: i64, ids: &[i64]) -> Result<()> {
        self.update_each(
            "DELETE FROM album_assets WHERE album_id=?1 AND asset_id=?2",
            ids,
            |st, id| st.execute(params![album, id]),
        )
    }

    pub fn albums(&self) -> Result<Vec<Album>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT al.id, al.name, al.parent_id, al.is_folder,
                    (SELECT COUNT(*) FROM album_assets aa JOIN assets a ON a.id=aa.asset_id
                       WHERE aa.album_id=al.id AND a.trashed_at IS NULL AND a.hidden=0),
                    COALESCE(
                      (SELECT a.id FROM assets a JOIN album_assets aa ON aa.asset_id=a.id
                         WHERE a.id=al.cover_id AND aa.album_id=al.id AND a.trashed_at IS NULL AND a.hidden=0),
                      (SELECT aa.asset_id FROM album_assets aa JOIN assets a ON a.id=aa.asset_id
                         WHERE aa.album_id=al.id AND a.trashed_at IS NULL AND a.hidden=0
                         ORDER BY a.taken_at DESC LIMIT 1)),
                    al.sort
             FROM albums al ORDER BY al.is_folder DESC, al.name COLLATE NOCASE",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Album {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    parent_id: r.get(2)?,
                    is_folder: r.get(3)?,
                    count: r.get(4)?,
                    cover: r.get(5)?,
                    sort: AlbumSort::from_i64(r.get(6)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- Volti e persone ----

    /// Prossimi elementi da analizzare per i volti (foto, non video né screenshot).
    /// Una versione alla volta (di solito c'è solo la 0): con l'uguaglianza
    /// l'indice `assets_faces_todo` dà già l'ordine, senza ordinare tutto.
    pub fn faces_pending(&self, version: i64, limit: usize) -> Result<Vec<i64>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id FROM assets WHERE faces_ver = ?1 AND kind != 'video' AND is_component = 0
               AND trashed_at IS NULL AND screenshot = 0 ORDER BY taken_at DESC LIMIT ?2",
        )?;
        let mut out: Vec<i64> = Vec::with_capacity(limit);
        for v in 0..version.max(0) {
            if out.len() >= limit {
                break;
            }
            let rows = st.query_map(params![v, (limit - out.len()) as i64], |r| r.get(0))?;
            for id in rows {
                out.push(id?);
            }
        }
        Ok(out)
    }

    /// Avanzamento dell'analisi: (analizzate, totale).
    pub fn faces_progress(&self, version: i64) -> Result<(i64, i64)> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(faces_ver >= ?1), 0), COUNT(*) FROM assets
             WHERE kind != 'video' AND is_component = 0 AND trashed_at IS NULL AND screenshot = 0",
            [version],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// Segna una foto come analizzata senza volti (es. file illeggibile).
    pub fn mark_faces_done(&self, asset: i64, version: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE assets SET faces_ver=?2 WHERE id=?1",
            params![asset, version],
        )?;
        Ok(())
    }

    /// Salva i volti trovati in una foto (al posto di quelli automatici di
    /// un'analisi precedente). Restituisce gli id dei nuovi volti e quelli
    /// eliminati con il loro vettore (i ritagli in cache vanno cancellati,
    /// il raggruppamento in memoria aggiornato).
    pub fn save_faces(
        &self,
        asset: i64,
        version: i64,
        faces: &[crate::faces::Face],
    ) -> Result<(Vec<i64>, Vec<RemovedFace>)> {
        self.atomic(|| {
            let removed: Vec<RemovedFace> = {
                let mut st = self.conn.prepare_cached("DELETE FROM faces WHERE asset_id=?1 AND manual=0 RETURNING id, embedding, person_id")?;
                let v = st.query_map([asset], removed_face)?.collect::<rusqlite::Result<_>>()?;
                v
            };
            let mut ids = Vec::with_capacity(faces.len());
            let mut st = self.conn.prepare_cached(
                "INSERT INTO faces(asset_id, x, y, w, h, score, embedding) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            )?;
            for f in faces {
                let [x, y, w, h] = f.rect.map(f64::from);
                st.execute(params![asset, x, y, w, h, f.score as f64, crate::faces::embedding_to_bytes(&f.embedding)])?;
                ids.push(self.conn.last_insert_rowid());
            }
            self.mark_faces_done(asset, version)?;
            Ok((ids, removed))
        })
    }

    /// Volti ancora senza persona (e non tolti a mano), con il loro vettore:
    /// gli unici da raggruppare.
    pub fn unassigned_faces(&self) -> Result<Vec<(i64, Vec<f32>)>> {
        let mut st = self.conn.prepare(
            "SELECT id, embedding FROM faces WHERE person_id IS NULL AND manual = 0 ORDER BY id",
        )?;
        let v = st
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    crate::faces::embedding_from_bytes(r.get_ref(1)?.as_blob()?),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Tutto ciò che serve per ricostruire il raggruppamento dei volti, letto
    /// in un'unica transazione (una sola fotografia coerente del catalogo):
    /// somme per persona (vedi [`person_sums`](Self::person_sums)), volti
    /// in attesa (vedi [`unassigned_faces`](Self::unassigned_faces)) e gli id
    /// di tutti i volti contati nell'una o negli altri. Un volto eliminato
    /// che non è tra questi id non va tolto dal raggruppamento ricostruito:
    /// la fotografia lo esclude già.
    pub fn face_cluster_snapshot(&self) -> Result<FaceClusterSnapshot> {
        self.atomic(|| {
            let sums = self.person_sums()?;
            let unassigned = self.unassigned_faces()?;
            let mut ids: std::collections::HashSet<i64> = {
                let mut st = self
                    .conn
                    .prepare("SELECT id FROM faces WHERE person_id IS NOT NULL")?;
                let v = st
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                v
            };
            ids.extend(unassigned.iter().map(|(id, _)| *id));
            Ok(FaceClusterSnapshot {
                sums,
                unassigned,
                ids,
            })
        })
    }

    /// Somma dei vettori dei volti di ogni persona (il centro, da
    /// normalizzare): letta in streaming, senza tenere in memoria i vettori.
    pub fn person_sums(&self) -> Result<Vec<(i64, Vec<f32>)>> {
        let mut st = self.conn.prepare(
            "SELECT person_id, embedding FROM faces WHERE person_id IS NOT NULL ORDER BY person_id",
        )?;
        let mut rows = st.query([])?;
        let mut out: Vec<(i64, Vec<f32>)> = Vec::new();
        while let Some(r) = rows.next()? {
            let p: i64 = r.get(0)?;
            let v = crate::faces::embedding_from_bytes(r.get_ref(1)?.as_blob()?);
            match out.last_mut() {
                Some((lp, sum)) if *lp == p && sum.len() == v.len() => {
                    sum.iter_mut().zip(&v).for_each(|(a, b)| *a += b)
                }
                Some((lp, _)) if *lp == p => {}
                _ => out.push((p, v)),
            }
        }
        Ok(out)
    }

    /// Applica un raggruppamento: `assign` = (volto, persona); `new_groups` =
    /// gruppi di volti che diventano nuove persone senza nome. Restituisce
    /// gli id delle nuove persone, nell'ordine dei gruppi. Le assegnazioni a
    /// una persona che nel frattempo non esiste più (unita a un'altra) e ai
    /// volti già sistemati dall'utente vengono ignorate.
    pub fn apply_clusters(
        &self,
        assign: &[(i64, i64)],
        new_groups: &[Vec<i64>],
        now: i64,
    ) -> Result<Vec<i64>> {
        self.atomic(|| {
            let mut st = self.conn.prepare_cached(
                "UPDATE faces SET person_id=?2 WHERE id=?1 AND manual=0 AND person_id IS NULL
                   AND EXISTS (SELECT 1 FROM persons WHERE id=?2)",
            )?;
            for (f, p) in assign {
                st.execute(params![f, p])?;
            }
            let mut created = Vec::with_capacity(new_groups.len());
            for g in new_groups {
                self.conn
                    .execute("INSERT INTO persons(created_at) VALUES (?1)", [now])?;
                let p = self.conn.last_insert_rowid();
                for f in g {
                    st.execute(params![f, p])?;
                }
                created.push(p);
            }
            self.drop_empty_persons()?;
            Ok(created)
        })
    }

    /// "Non è questa persona" per più foto insieme: i volti di `person` in
    /// quelle foto restano senza persona e il raggruppamento non li riassegna.
    /// Restituisce quanti volti sono stati staccati.
    pub fn remove_from_person(&self, person: i64, assets: &[i64]) -> Result<usize> {
        self.person_edited();
        let json = serde_json::to_string(assets)?;
        self.atomic(|| {
            let n = self.conn.execute(
                "UPDATE faces SET person_id = NULL, manual = 1
                 WHERE person_id = ?1 AND asset_id IN (SELECT value FROM json_each(?2))",
                params![person, json],
            )?;
            self.drop_empty_persons()?;
            Ok(n)
        })
    }

    fn person_edited(&self) {
        self.person_edits.set(self.person_edits.get() + 1);
    }

    /// Numero di modifiche dell'utente a persone e volti (vedi `person_edits`).
    pub fn person_edits(&self) -> u64 {
        self.person_edits.get()
    }

    /// Elimina le persone senza nome rimaste senza volti.
    fn drop_empty_persons(&self) -> Result<()> {
        self.conn.execute(
            "DELETE FROM persons WHERE name IS NULL AND id NOT IN (SELECT person_id FROM faces WHERE person_id IS NOT NULL)",
            [],
        )?;
        Ok(())
    }

    /// Persone da mostrare: prima quelle con un nome, poi le altre per numero
    /// di foto (solo se compaiono in almeno `min_unnamed` foto).
    pub fn persons(&self, min_unnamed: i64) -> Result<Vec<Person>> {
        let mut st = self.conn.prepare_cached(
            "SELECT p.id, p.name, COUNT(DISTINCT a.id),
                    (SELECT f2.id FROM faces f2 JOIN assets a2 ON a2.id = f2.asset_id
                      WHERE f2.person_id = p.id AND a2.trashed_at IS NULL AND a2.hidden = 0
                      ORDER BY f2.manual DESC, f2.score * f2.w DESC LIMIT 1)
             FROM persons p JOIN faces f ON f.person_id = p.id
             JOIN assets a ON a.id = f.asset_id AND a.trashed_at IS NULL AND a.hidden = 0
             WHERE p.hidden = 0
             GROUP BY p.id
             HAVING p.name IS NOT NULL OR COUNT(DISTINCT a.id) >= ?1
             ORDER BY p.name IS NULL, p.name COLLATE NOCASE, COUNT(DISTINCT a.id) DESC",
        )?;
        let v = st
            .query_map([min_unnamed], |r| {
                Ok(Person {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    count: r.get(2)?,
                    face: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Dà un nome a una persona. Se un'altra persona ha già quel nome, le due
    /// vengono unite: restituisce l'id di quella che resta.
    pub fn name_person(&self, id: i64, name: Option<&str>) -> Result<i64> {
        self.person_edited();
        let name = name.map(str::trim).filter(|n| !n.is_empty());
        if let Some(n) = name {
            let other: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM persons WHERE name = ?1 COLLATE NOCASE AND id != ?2",
                    params![n, id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(o) = other {
                self.merge_persons(id, o)?;
                return Ok(o);
            }
        }
        self.conn
            .execute("UPDATE persons SET name=?2 WHERE id=?1", params![id, name])?;
        Ok(id)
    }

    /// Sposta tutti i volti di `from` in `into` ed elimina `from`.
    pub fn merge_persons(&self, from: i64, into: i64) -> Result<()> {
        self.person_edited();
        if from == into {
            return Ok(());
        }
        self.atomic(|| {
            self.conn.execute(
                "UPDATE faces SET person_id=?2, manual=1 WHERE person_id=?1",
                params![from, into],
            )?;
            self.conn
                .execute("DELETE FROM persons WHERE id=?1", [from])?;
            Ok(())
        })
    }

    /// Nasconde (o rimostra) una persona dall'elenco.
    pub fn set_person_hidden(&self, id: i64, hidden: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE persons SET hidden=?2 WHERE id=?1",
            params![id, hidden],
        )?;
        Ok(())
    }

    /// Assegna un volto a una persona. `None` = "non è questa persona": il
    /// volto resta senza persona e il raggruppamento automatico non lo riassegna.
    pub fn set_face_person(&self, face: i64, person: Option<i64>) -> Result<()> {
        self.person_edited();
        self.atomic(|| {
            self.conn.execute(
                "UPDATE faces SET person_id=?2, manual=1 WHERE id=?1",
                params![face, person],
            )?;
            self.drop_empty_persons()
        })
    }

    /// Persona con quel nome (creata se non esiste).
    pub fn person_by_name(&self, name: &str, now: i64) -> Result<i64> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), tr!(EmptyName));
        if let Some(id) = self
            .conn
            .query_row(
                "SELECT id FROM persons WHERE name = ?1 COLLATE NOCASE",
                [name],
                |r| r.get(0),
            )
            .optional()?
        {
            return Ok(id);
        }
        self.conn.execute(
            "INSERT INTO persons(name, created_at) VALUES (?1, ?2)",
            params![name, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Volti di una foto, con il nome della persona se nota.
    pub fn asset_faces(&self, asset: i64) -> Result<Vec<FaceInfo>> {
        let mut st = self.conn.prepare_cached(
            "SELECT f.id, f.x, f.y, f.w, f.h, f.person_id, p.name FROM faces f
             LEFT JOIN persons p ON p.id = f.person_id WHERE f.asset_id = ?1 ORDER BY f.x",
        )?;
        let v = st
            .query_map([asset], |r| {
                Ok(FaceInfo {
                    id: r.get(0)?,
                    rect: [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?],
                    person_id: r.get(5)?,
                    name: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Foto e riquadro di un volto (per ritagliarne l'immagine).
    pub fn face_rect(&self, face: i64) -> Result<Option<(i64, [f64; 4])>> {
        Ok(self
            .conn
            .query_row(
                "SELECT asset_id, x, y, w, h FROM faces WHERE id=?1",
                [face],
                |r| Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?])),
            )
            .optional()?)
    }

    /// Vero se il catalogo non ha ancora nessun elemento.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(!self
            .conn
            .prepare_cached("SELECT 1 FROM assets LIMIT 1")?
            .exists([])?)
    }

    /// Tutto ciò che un export della libreria comprende: elementi non nel
    /// cestino (anche nascosti), senza le parti collegate (escono con la foto).
    pub fn library_ids(&self) -> Result<Vec<i64>> {
        let mut st = self.conn.prepare("SELECT id FROM assets WHERE trashed_at IS NULL AND is_component = 0 ORDER BY taken_at, id")?;
        let v = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Elementi che hanno miniature e anteprime (tutti tranne le parti collegate).
    pub fn display_ids(&self) -> Result<Vec<i64>> {
        let mut st = self.conn.prepare(
            "SELECT id FROM assets WHERE is_component = 0 ORDER BY taken_at DESC, id DESC",
        )?;
        let v = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Aggiorna le statistiche usate dal pianificatore di SQLite (dopo import,
    /// analisi dei volti, alla chiusura): costa poco e tiene buoni gli indici.
    pub fn optimize(&self) {
        if let Err(e) = self.conn.execute_batch("PRAGMA optimize;") {
            log::warn!("PRAGMA optimize: {e}");
        }
    }

    /// Righe scritte da questa connessione da quando è aperta.
    pub fn total_changes(&self) -> u64 {
        self.conn.total_changes()
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn stats(&self) -> Result<Stats> {
        // Ogni conteggio legge solo un indice "coprente" (griglia, RAW, mappa),
        // mai le righe complete: istantaneo anche con centinaia di migliaia di foto.
        Ok(self.conn.query_row(
            "SELECT g.n, g.photos, g.videos,
               (SELECT COUNT(*) FROM assets WHERE kind='raw' AND trashed_at IS NULL AND hidden=0),
               b.orig, b.stored,
               (SELECT COUNT(*) FROM assets WHERE lat IS NOT NULL AND trashed_at IS NULL AND hidden=0 AND is_component=0)
             FROM (SELECT COUNT(*) AS n, COALESCE(SUM(kind='image'),0) AS photos, COALESCE(SUM(kind='video'),0) AS videos
                   FROM assets WHERE trashed_at IS NULL AND hidden=0 AND is_component=0) g,
                  (SELECT COALESCE(SUM(orig_size),0) AS orig, COALESCE(SUM(stored_size),0) AS stored FROM blobs) b",
            [],
            |r| {
                Ok(Stats {
                    assets: r.get(0)?,
                    photos: r.get(1)?,
                    videos: r.get(2)?,
                    raws: r.get(3)?,
                    orig_bytes: r.get(4)?,
                    stored_bytes: r.get(5)?,
                    geotagged: r.get(6)?,
                })
            },
        )?)
    }
}

/// Mese da un nome in una delle lingue dell'interfaccia, qualunque sia quella
/// attiva ("agosto", "August", "août"/"aout", "серпень"/"серпня", "августа"…).
/// Le abbreviazioni di 3 lettere ("ago", "aug") valgono solo per italiano e
/// inglese: in altre lingue coinciderebbero con parole comuni (portoghese "out").
fn month_number(w: &str) -> Option<u32> {
    const IT: [&str; 12] = [
        "gennaio",
        "febbraio",
        "marzo",
        "aprile",
        "maggio",
        "giugno",
        "luglio",
        "agosto",
        "settembre",
        "ottobre",
        "novembre",
        "dicembre",
    ];
    const EN: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    // Senza accenti (si confronta con la parola privata degli accenti).
    const OTHER: [[&str; 12]; 8] = [
        [
            "janvier",
            "fevrier",
            "mars",
            "avril",
            "mai",
            "juin",
            "juillet",
            "aout",
            "septembre",
            "octobre",
            "novembre",
            "decembre",
        ],
        [
            "januar",
            "februar",
            "marz",
            "april",
            "mai",
            "juni",
            "juli",
            "august",
            "september",
            "oktober",
            "november",
            "dezember",
        ],
        [
            "enero",
            "febrero",
            "marzo",
            "abril",
            "mayo",
            "junio",
            "julio",
            "agosto",
            "septiembre",
            "octubre",
            "noviembre",
            "diciembre",
        ],
        [
            "janeiro",
            "fevereiro",
            "marco",
            "abril",
            "maio",
            "junho",
            "julho",
            "agosto",
            "setembro",
            "outubro",
            "novembro",
            "dezembro",
        ],
        // Ucraino e russo: nominativo e genitivo («12 серпня», «12 августа»).
        [
            "січень",
            "лютий",
            "березень",
            "квітень",
            "травень",
            "червень",
            "липень",
            "серпень",
            "вересень",
            "жовтень",
            "листопад",
            "грудень",
        ],
        [
            "січня",
            "лютого",
            "березня",
            "квітня",
            "травня",
            "червня",
            "липня",
            "серпня",
            "вересня",
            "жовтня",
            "листопада",
            "грудня",
        ],
        [
            "январь",
            "февраль",
            "март",
            "апрель",
            "май",
            "июнь",
            "июль",
            "август",
            "сентябрь",
            "октябрь",
            "ноябрь",
            "декабрь",
        ],
        [
            "января",
            "февраля",
            "марта",
            "апреля",
            "мая",
            "июня",
            "июля",
            "августа",
            "сентября",
            "октября",
            "ноября",
            "декабря",
        ],
    ];
    // Nome intero oppure abbreviazione di 3 lettere ("ago", "dic").
    let find = |names: &[&str; 12]| {
        names
            .iter()
            .position(|n| *n == w || (w.len() == 3 && n.starts_with(w)))
    };
    if let Some(i) = find(&IT).or_else(|| find(&EN)) {
        return Some(i as u32 + 1);
    }
    let plain = strip_accents(w);
    let plain = match plain.as_str() {
        "maerz" => "marz",
        "setiembre" => "septiembre",
        "janner" => "januar",
        p => p,
    };
    OTHER
        .iter()
        .find_map(|names| names.iter().position(|n| *n == plain))
        .map(|i| i as u32 + 1)
}

/// Lettere latine accentate ridotte alla base ("août" → "aout", "märz" → "marz").
fn strip_accents(w: &str) -> String {
    w.chars()
        .map(|c| match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' => 'a',
            'è' | 'é' | 'ê' | 'ë' => 'e',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
            'ù' | 'ú' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            c => c,
        })
        .collect()
}

/// Tiene solo le righe con un hash valido; le altre finiscono nel registro.
fn valid_only<T>(rows: Vec<T>, table: &str, hash: impl Fn(&T) -> &String) -> Vec<T> {
    let before = rows.len();
    let v: Vec<T> = rows
        .into_iter()
        .filter(|r| is_valid_hash(hash(r)))
        .collect();
    if v.len() < before {
        log::warn!(
            "{table}: {} righe con un hash non valido ignorate",
            before - v.len()
        );
    }
    v
}

/// Cartella dei backup del catalogo, accanto a `library.db`.
/// Controllo di integrità completo di un catalogo su disco (aperto in sola
/// lettura, senza toccarlo). Errore se SQLite trova problemi.
pub fn check_integrity(path: &Path, quick: bool) -> Result<()> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // `quick_check` salta il confronto tra tabelle e indici: molto più
    // veloce su cataloghi grandi, abbastanza per una copia appena fatta.
    let pragma = if quick { "PRAGMA quick_check(1)" } else { "PRAGMA integrity_check(1)" };
    let res: String = conn.query_row(pragma, [], |r| r.get(0))?;
    anyhow::ensure!(res == "ok", "{}: {res}", tr!(CatalogDamaged));
    Ok(())
}

pub fn backup_dir(db_path: &Path) -> std::path::PathBuf {
    db_path.parent().unwrap_or(Path::new(".")).join("backups")
}

/// Backup di sicurezza tenuti per ogni tipo (prima di un import, prima di un
/// ripristino, catalogo danneggiato, prima delle migrazioni): i 2 più
/// recenti, i più vecchi vengono eliminati. Per quelli periodici vale
/// [`AUTO_BACKUPS_KEPT`]; quelli manuali non si eliminano mai da soli.
pub const BACKUPS_KEPT_PER_LABEL: usize = 2;

/// Etichetta dei backup periodici fatti all'apertura (nome dei file su
/// disco: non va cambiata).
pub const AUTO_BACKUP_LABEL: &str = "automatico";

/// Backup periodici tenuti (al massimo uno ogni 24 ore, solo se il catalogo
/// è cambiato e se un altro backup non è già in corso).
pub const AUTO_BACKUPS_KEPT: usize = 3;

/// Quanti backup tenere per un tipo.
fn kept_for(family: &str) -> usize {
    if family == AUTO_BACKUP_LABEL {
        AUTO_BACKUPS_KEPT
    } else {
        BACKUPS_KEPT_PER_LABEL
    }
}

/// Famiglia di un backup fatto dall'app, dal nome del file
/// (`library-AAAAMMGG-HHMMSS-<etichetta>.db`): i backup della stessa famiglia
/// si contano insieme per la pulizia (vedi `kept_for`). `None` per quelli da
/// non toccare mai (manuali o sconosciuti). I backup prima delle migrazioni
/// (`prima-della-vN`) sono una famiglia sola, qualunque sia la versione.
/// `giornaliero` è l'etichetta usata dalle versioni precedenti per i backup
/// periodici (ora `automatico`): conta nella stessa famiglia, così i
/// vecchi escono man mano che se ne fanno di nuovi.
fn backup_family(name: &str) -> Option<&'static str> {
    let label = name
        .strip_prefix("library-")?
        .strip_suffix(".db")?
        .get(16..)?;
    match label {
        "prima-dell-import" => Some("prima-dell-import"),
        "prima-del-ripristino" => Some("prima-del-ripristino"),
        "danneggiato" => Some("danneggiato"),
        // Legacy: backup periodici delle versioni precedenti.
        "giornaliero" | "automatico" => Some(AUTO_BACKUP_LABEL),
        l if l.starts_with("prima-della-v") => Some("prima-della-v"),
        _ => None,
    }
}

/// Suffisso delle copie del catalogo (e di WAL e indice) fatte da parte
/// all'inizio di un ripristino, nella cartella dei backup.
pub const RESTORE_ASIDE_SUFFIX: &str = ".ripristino.tmp";

/// Dopo quanto un file temporaneo nella cartella dei backup (backup in
/// scrittura, copia da parte di un ripristino) è un resto da togliere.
const BACKUP_TEMP_STALE: std::time::Duration = std::time::Duration::from_secs(600);

/// Cartelle dei backup con un ripristino in corso in questo processo: le
/// loro copie da parte (`RESTORE_ASIDE_SUFFIX`) non si toccano, qualunque
/// sia la data del file (la copia può avere quella del catalogo).
static RESTORES_IN_PROGRESS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

fn restore_key(dir: &Path) -> std::path::PathBuf {
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
}

/// Un ripristino comincia a mettere copie da parte in `dir`: fino a
/// `restore_aside_end` la pulizia non le tocca.
pub(crate) fn restore_aside_begin(dir: &Path) {
    let key = restore_key(dir);
    RESTORES_IN_PROGRESS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(key);
}

/// Vedi `restore_aside_begin` (una voce sola per chiamata).
pub(crate) fn restore_aside_end(dir: &Path) {
    let key = restore_key(dir);
    let mut g = RESTORES_IN_PROGRESS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(i) = g.iter().position(|k| *k == key) {
        g.remove(i);
    }
}

pub(crate) fn restore_in_progress(dir: &Path) -> bool {
    let key = restore_key(dir);
    RESTORES_IN_PROGRESS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&key)
}

/// Backup in corso di ripristino in questo processo (percorso completo): la
/// pulizia non li elimina finché il ripristino non è finito, anche se nel
/// frattempo un backup nuovo della stessa famiglia li rende i più vecchi.
static PROTECTED_BACKUPS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// Protegge un backup dalla pulizia finché vive (vedi `PROTECTED_BACKUPS`).
pub(crate) struct ProtectedBackup(std::path::PathBuf);

impl ProtectedBackup {
    pub(crate) fn new(path: &Path) -> Self {
        let key = restore_key(path);
        PROTECTED_BACKUPS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(key.clone());
        Self(key)
    }
}

impl Drop for ProtectedBackup {
    fn drop(&mut self) {
        let mut g = PROTECTED_BACKUPS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = g.iter().position(|k| *k == self.0) {
            g.remove(i);
        }
    }
}

fn is_protected_backup(path: &Path) -> bool {
    let key = restore_key(path);
    PROTECTED_BACKUPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&key)
}

/// Elimina i backup automatici oltre i più recenti per ogni tipo, ciascuno
/// con il suo WAL e il suo indice (`-wal`, `-shm`, presenti nelle copie
/// grezze di un catalogo danneggiato), più i temporanei rimasti da backup o
/// ripristini interrotti (più vecchi di 10 minuti).
pub fn prune_backups(dir: &Path) {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect();
    // Il nome comincia con data e ora: in ordine inverso, i più recenti prima.
    names.sort_by(|a, b| b.cmp(a));
    let remove = |n: &str| match std::fs::remove_file(dir.join(n)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("{n}: backup vecchio non eliminato: {e}"),
    };
    let mut seen: std::collections::HashMap<&'static str, usize> = std::collections::HashMap::new();
    let restoring = restore_in_progress(dir);
    for n in &names {
        let aside = n.ends_with(RESTORE_ASIDE_SUFFIX);
        let temp = (n.starts_with(".library-") && n.ends_with(".tmp")) || aside;
        if temp {
            // Copie da parte di un ripristino ancora in corso: servono.
            if aside && restoring {
                continue;
            }
            let old = std::fs::metadata(dir.join(n))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|a| a > BACKUP_TEMP_STALE);
            if old {
                remove(n);
            }
            continue;
        }
        let Some(f) = backup_family(n) else { continue };
        let k = seen.entry(f).or_default();
        *k += 1;
        if *k > kept_for(f) {
            // Un backup che si sta ripristinando resta (si toglie alla
            // prossima pulizia).
            if is_protected_backup(&dir.join(n)) {
                continue;
            }
            // WAL e indice prima del catalogo: mai rimasti senza il loro file.
            remove(&format!("{n}-wal"));
            remove(&format!("{n}-shm"));
            remove(n);
        }
    }
}

/// Versione del formato letta dal catalogo: un intero da 1 in su (anche
/// scritto come testo); `None` per qualunque altro valore.
fn schema_number(v: &rusqlite::types::Value) -> Option<i64> {
    use rusqlite::types::Value;
    let n = match v {
        Value::Integer(n) => *n,
        Value::Text(t) => t.trim().parse().ok()?,
        _ => return None,
    };
    (n >= 1).then_some(n)
}

/// Dati temporanei di SQLite su file (`PRAGMA temp_store = FILE`) finché
/// vive: al drop tornano in memoria.
struct TempOnDisk<'a>(&'a Connection);

impl Drop for TempOnDisk<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.0.execute_batch("PRAGMA temp_store = MEMORY;") {
            log::warn!("temp_store non riportato in memoria: {e}");
        }
    }
}

/// Spazio libero richiesto per un backup, in multipli della dimensione del
/// catalogo: la copia stessa più il margine per il WAL e per il lavoro
/// dell'app (un disco riempito dal backup bloccherebbe tutto il resto).
const BACKUP_SPACE_FACTOR: u64 = 3;

/// Tipo di backup, per lo spazio libero che richiede.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackupKind {
    /// Backup ordinario: [`BACKUP_SPACE_FACTOR`] volte il catalogo.
    Normal,
    /// Backup prima di una migrazione dello schema: senza, la libreria non
    /// si apre, quindi basta la copia più un quinto di margine (vedi
    /// [`backup_space_needed`]).
    Migration,
}

/// Spazio libero richiesto per il backup di un catalogo di `size` byte.
fn backup_space_needed(size: u64, kind: BackupKind) -> u64 {
    match kind {
        BackupKind::Normal => size.saturating_mul(BACKUP_SPACE_FACTOR),
        BackupKind::Migration => size.saturating_add(size / 5),
    }
}

/// Errore con il tipo `NoSpace` se `free` (sconosciuto: si prova) non basta
/// per un backup che richiede `needed` byte.
fn check_backup_space(needed: u64, free: Option<u64>, kind: BackupKind) -> Result<()> {
    let Some(free) = free.filter(|&f| f < needed) else {
        return Ok(());
    };
    let (needed, free) = (crate::i18n::fmt_bytes(needed), crate::i18n::fmt_bytes(free));
    // Con il tipo: prima di un import l'interfaccia offre "Importa
    // comunque" (senza backup); prima di una migrazione si spiega che la
    // libreria si apre solo liberando spazio.
    let msg = match kind {
        BackupKind::Normal => tr!(BackupNoSpace, needed = needed, free = free),
        BackupKind::Migration => tr!(MigrationNoSpace, needed = needed, free = free),
    };
    Err(crate::error::coded(crate::error::ErrorKind::NoSpace, msg))
}

fn backup_to(conn: &Connection, dir: &Path, label: &str) -> Result<std::path::PathBuf> {
    backup_to_with(conn, dir, label, BackupKind::Normal)
}

fn backup_to_with(
    conn: &Connection,
    dir: &Path,
    label: &str,
    kind: BackupKind,
) -> Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)?;
    let size: i64 = conn.query_row(
        "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
        [],
        |r| r.get(0),
    )?;
    let needed = backup_space_needed(size.max(0) as u64, kind);
    check_backup_space(needed, crate::store::free_space(dir), kind)?;
    // Nome libero: due backup nello stesso secondo (es. uno automatico e
    // uno manuale con la stessa etichetta) non si sovrascrivono; si passa al
    // secondo successivo, così i nomi restano in ordine di tempo.
    let mut when = chrono::Local::now();
    let (dest, tmp) = loop {
        let stamp = when.format("%Y%m%d-%H%M%S");
        let dest = dir.join(format!("library-{stamp}-{label}.db"));
        let tmp = dir.join(format!(".library-{stamp}-{label}.tmp"));
        if !dest.exists() && !tmp.exists() {
            break (dest, tmp);
        }
        when += chrono::Duration::seconds(1);
    };
    // Una copia a metà (disco pieno, errore) non resta.
    if let Err(e) = conn.execute("VACUUM INTO ?1", [tmp.to_string_lossy()]) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = crate::store::full_sync_path(&tmp)
        .map_err(anyhow::Error::from)
        .and_then(|_| Ok(std::fs::rename(&tmp, &dest)?))
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // La rinomina deve arrivare sul disco come il contenuto.
    crate::store::sync_dir(dir);
    prune_backups(dir);
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Db {
        fn insert_blob_test(&self, hash: &str, codec: &str, orig: u64, stored: u64) -> Result<()> {
            self.insert_blob(hash, Codec::parse(codec)?, orig, stored, false)
        }
    }

    #[test]
    fn purge_remembers_apple_items_and_keeps_shared_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.insert_blob_test("orig", "raw", 10, 10).unwrap();
        db.insert_blob_test("render", "raw", 5, 5).unwrap();
        let mk = |h: &str| NewAsset {
            hash: h.into(),
            kind: "image".into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        let (id, _) = db.insert_asset(&mk("orig"), 0).unwrap();
        let (rid, _) = db.insert_asset(&mk("render"), 0).unwrap();
        db.set_edited(id, "render", "jpg").unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [rid])
            .unwrap();
        db.map_source("applephotos", "UUID-1", id).unwrap();
        let al = db.create_album("Mare", None, false, 0, None).unwrap();
        db.add_to_album(al, &[id]).unwrap();

        // Fuori dal cestino non si elimina nulla.
        let p = db.purge(&[id]).unwrap();
        assert_eq!((p.ids.len(), p.freed.len()), (0, 0));
        assert!(db.asset(id).unwrap().is_some());
        db.trash(&[id], Some(1)).unwrap();

        let p = db.purge(&[id]).unwrap();
        assert_eq!(p.ids, [id]);
        let mut hs: Vec<_> = p.freed.iter().map(|(h, _)| h.as_str()).collect();
        hs.sort();
        assert_eq!(hs, ["orig", "render"], "originale e modifica liberati");
        assert!(
            db.asset(rid).unwrap().is_none(),
            "la render modificata se ne va con la foto"
        );
        assert!(db.is_tombstoned("applephotos", "UUID-1").unwrap());
        assert!(db.source_asset("applephotos", "UUID-1").unwrap().is_none());
        assert_eq!(db.grid(Filter::Album(al)).unwrap().len(), 0);
    }

    #[test]
    fn albums_reference_without_duplication() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.insert_blob_test("h1", "raw", 10, 10).unwrap();
        let a = NewAsset {
            hash: "h1".into(),
            kind: "image".into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        let (id, new) = db.insert_asset(&a, 0).unwrap();
        assert!(new);
        let (id2, new2) = db.insert_asset(&a, 0).unwrap();
        assert_eq!(id, id2);
        assert!(!new2);
        let al1 = db.create_album("Mare", None, false, 0, None).unwrap();
        let al2 = db.create_album("Estate", None, false, 0, None).unwrap();
        db.add_to_album(al1, &[id]).unwrap();
        db.add_to_album(al2, &[id]).unwrap();
        assert_eq!(db.grid(Filter::Album(al1)).unwrap().len(), 1);
        let n: i64 = db
            .conn
            .query_row(
                "SELECT count(*) FROM album_assets WHERE asset_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 2);
        db.delete_album(al1).unwrap();
        assert_eq!(db.grid(Filter::All).unwrap().len(), 1);
        assert_eq!(db.stats().unwrap().orig_bytes, 10);
    }

    /// Catalogo come lo lascia la v0.1.3 (schema v3): `n` elementi importati
    /// da cartella, ognuno con un volto (vettori f32), qualche eliminazione
    /// ricordata e l'indice della griglia nella forma di allora.
    fn v3_catalog(path: &Path, n: i64) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch("ALTER TABLE assets ADD COLUMN adj_ver INTEGER NOT NULL DEFAULT 0;")
            .unwrap();
        c.execute_batch(MIGRATIONS[0]).unwrap();
        c.execute_batch(MIGRATIONS[1]).unwrap();
        c.execute_batch(
            "INSERT INTO meta VALUES ('schema_version','3');
             CREATE INDEX assets_grid ON assets(taken_at DESC, id DESC, width, height, kind,
               favorite, live_video_id, adj_ver) WHERE trashed_at IS NULL AND hidden=0 AND is_component=0;
             INSERT INTO persons(id, name, created_at) VALUES (1, 'Anna', 0);",
        )
        .unwrap();
        let tx = c.unchecked_transaction().unwrap();
        for i in 1..=n {
            let h = format!("{i:064x}");
            tx.execute("INSERT INTO blobs VALUES (?1,'raw',1000,1000)", [&h])
                .unwrap();
            tx.execute(
                "INSERT INTO assets(id,hash,kind,filename,ext,taken_at,imported_at) VALUES (?1,?2,'image',?3,'jpg',?1,0)",
                params![i, h, format!("IMG_{i:05}.JPG")],
            )
            .unwrap();
            let src = format!("/Users/qualcuno/Pictures/Vacanze 2023/Scheda SD/DCIM/100CANON/IMG_{i:05}.JPG|4123456|1692000000123456789");
            tx.execute(
                "INSERT INTO source_map VALUES ('folder', ?1, ?2)",
                params![src, i],
            )
            .unwrap();
            let v: Vec<f32> = (0..128)
                .map(|k| (((i * 31 + k) % 97) as f32 - 48.0) / 600.0)
                .collect();
            let b: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            tx.execute(
                "INSERT INTO faces(asset_id,x,y,w,h,score,embedding,person_id) VALUES (?1,0.1,0.1,0.2,0.2,0.9,?2,?3)",
                params![i, b, if i % 2 == 0 { Some(1) } else { None }],
            )
            .unwrap();
            if i % 10 == 0 {
                tx.execute(
                    "INSERT INTO tombstones VALUES ('applephotos', ?1)",
                    [format!("{:08X}-1111-2222-3333-{i:012X}", i)],
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    }

    #[test]
    fn migration_v5_keeps_data_and_indexes_keywords() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        v3_catalog(&path, 20);
        {
            // Catalogo v4 come lo lascia la v0.1.5.
            let c = Connection::open(&path).unwrap();
            c.execute_batch(MIGRATIONS[2]).unwrap();
            c.execute_batch(
                "UPDATE meta SET value='4' WHERE key='schema_version';
                 UPDATE assets SET title='Tramonto' WHERE id=3;",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), Some(5));
        // Dati e ricerca di prima restano.
        assert_eq!(db.grid(Filter::All).unwrap().len(), 20);
        let ids = |q: &str| -> Vec<i64> { db.search(q).unwrap().iter().map(|g| g.0).collect() };
        assert_eq!(ids("tramonto"), vec![3]);
        let rating: i64 = db
            .conn
            .query_row("SELECT rating FROM assets WHERE id=3", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rating, 0);
        // Le parole chiave entrano nella ricerca e la seguono nei cambi.
        db.conn
            .execute_batch(
                "INSERT INTO keywords(id, name, name_key, parent_id, created_at) VALUES (1, 'Montagna', 'montagna', NULL, 0);
                 INSERT INTO keywords(id, name, name_key, parent_id, created_at) VALUES (2, 'Dolomiti', 'dolomiti', 1, 0);
                 INSERT INTO keywords(id, name, name_key, parent_id, created_at) VALUES (3, 'Mare', 'mare', NULL, 0);
                 INSERT INTO asset_keywords VALUES (5, 2);
                 INSERT INTO asset_keywords VALUES (6, 1);",
            )
            .unwrap();
        assert_eq!(ids("dolomiti"), vec![5]);
        // Gli antenati entrano nella ricerca: "montagna" trova anche la foto
        // collegata solo a "Dolomiti".
        let mut m = ids("montagna");
        m.sort();
        assert_eq!(m, vec![5, 6]);
        // Spostare una parola chiave aggiorna le foto dei discendenti.
        db.conn
            .execute("UPDATE keywords SET parent_id=3 WHERE id=2", [])
            .unwrap();
        assert_eq!(ids("mare"), vec![5]);
        assert_eq!(ids("montagna"), vec![6]);
        db.conn
            .execute("UPDATE keywords SET parent_id=1 WHERE id=2", [])
            .unwrap();
        // Niente cicli, niente "|" nel nome, niente doppioni anche non ASCII.
        assert!(db
            .conn
            .execute("UPDATE keywords SET parent_id=2 WHERE id=1", [])
            .is_err());
        assert!(db
            .conn
            .execute("INSERT INTO keywords(name, name_key, created_at) VALUES ('a|b', 'a|b', 0)", [])
            .is_err());
        assert!(db
            .conn
            .execute("INSERT INTO keywords(name, name_key, created_at) VALUES ('MARE', 'mare', 0)", [])
            .is_err());
        assert!(db
            .conn
            .execute("UPDATE assets SET rating=6 WHERE id=1", [])
            .is_err());
        // Al massimo 8 livelli: una catena 100..107, poi un ramo di 3
        // livelli (200..202) che si può spostare solo dove ci sta.
        for i in 0..8 {
            let parent = if i == 0 { "NULL".to_string() } else { (99 + i).to_string() };
            db.conn
                .execute(
                    &format!("INSERT INTO keywords(id, parent_id, name, name_key, created_at) VALUES ({}, {parent}, 'l{i}', 'l{i}', 0)", 100 + i),
                    [],
                )
                .unwrap();
        }
        assert!(db
            .conn
            .execute("INSERT INTO keywords(id, parent_id, name, name_key, created_at) VALUES (108, 107, 'l8', 'l8', 0)", [])
            .is_err());
        db.conn
            .execute_batch(
                "INSERT INTO keywords(id, parent_id, name, name_key, created_at) VALUES (200, NULL, 'r0', 'r0', 0);
                 INSERT INTO keywords(id, parent_id, name, name_key, created_at) VALUES (201, 200, 'r1', 'r1', 0);
                 INSERT INTO keywords(id, parent_id, name, name_key, created_at) VALUES (202, 201, 'r2', 'r2', 0);",
            )
            .unwrap();
        assert!(db
            .conn
            .execute("UPDATE keywords SET parent_id=105 WHERE id=200", [])
            .is_err());
        db.conn
            .execute("UPDATE keywords SET parent_id=104 WHERE id=200", [])
            .unwrap();
        db.conn
            .execute("DELETE FROM keywords WHERE id IN (100, 200)", [])
            .unwrap();
        db.conn
            .execute("UPDATE keywords SET name='Alpi' WHERE id=2", [])
            .unwrap();
        assert!(ids("dolomiti").is_empty());
        assert_eq!(ids("alpi"), vec![5]);
        db.conn
            .execute("DELETE FROM asset_keywords WHERE asset_id=6", [])
            .unwrap();
        assert_eq!(ids("montagna"), vec![5]);
        // Eliminare la parola chiave padre toglie anche le figlie e i
        // collegamenti, e la ricerca non le trova più.
        db.conn
            .execute("DELETE FROM keywords WHERE id=1", [])
            .unwrap();
        assert!(ids("alpi").is_empty());
        let links: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM asset_keywords", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 0);
        // Coppie di doppioni ignorate: sempre con a < b.
        assert!(db
            .conn
            .execute("INSERT INTO dup_ignored VALUES (4, 2)", [])
            .is_err());
        // Identificativo della libreria: creato una volta e poi stabile.
        let id = db.library_id().unwrap();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        drop(db);
        assert_eq!(Db::open(&path).unwrap().library_id().unwrap(), id);
        let other = tempfile::tempdir().unwrap();
        let fresh = Db::open(&other.path().join("library.db")).unwrap();
        assert_ne!(fresh.library_id().unwrap(), id);
        assert_eq!(fresh.schema_version().unwrap(), Some(SCHEMA_VERSION));
    }

    #[test]
    fn migration_from_v3_keeps_data_and_halves_face_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        v3_catalog(&path, 50);
        let before: Vec<f32> = {
            let c = Connection::open(&path).unwrap();
            let b: Vec<u8> = c
                .query_row("SELECT embedding FROM faces WHERE asset_id=7", [], |r| {
                    r.get(0)
                })
                .unwrap();
            b.as_chunks::<4>()
                .0
                .iter()
                .map(|x| f32::from_le_bytes(*x))
                .collect()
        };
        let db = Db::open(&path).unwrap();
        let v: String = db
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION.to_string());
        // Backup della v3 prima della migrazione.
        let backups: Vec<String> = std::fs::read_dir(backup_dir(&path))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            backups
                .iter()
                .any(|b| b.ends_with(&format!("-prima-della-v{SCHEMA_VERSION}.db"))),
            "{backups:?}"
        );
        // Vettori dei volti: metà dei byte, stessi valori (entro l'errore di f16).
        let len: i64 = db
            .conn
            .query_row("SELECT MAX(length(embedding)) FROM faces", [], |r| r.get(0))
            .unwrap();
        assert_eq!(len, 256);
        let after = db
            .unassigned_faces()
            .unwrap()
            .into_iter()
            .find(|(id, _)| *id == 7)
            .unwrap()
            .1;
        assert_eq!(after.len(), 128);
        assert!(before.iter().zip(&after).all(|(a, b)| (a - b).abs() < 1e-3));
        assert_eq!(db.person_sums().unwrap().len(), 1);
        // Sorgenti ed eliminazioni ricordate intatte, tombstones senza rowid.
        assert_eq!(db.source_asset("folder", "/Users/qualcuno/Pictures/Vacanze 2023/Scheda SD/DCIM/100CANON/IMG_00042.JPG|4123456|1692000000123456789").unwrap(), Some(42));
        assert!(db
            .is_tombstoned(
                "applephotos",
                &format!("{:08X}-1111-2222-3333-{:012X}", 20, 20)
            )
            .unwrap());
        let sql: String = db
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='tombstones'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(sql.contains("WITHOUT ROWID"));
        let sql: String = db
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='source_map'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(sql.contains("WITHOUT ROWID") && sql.contains("ON DELETE CASCADE"));
        // L'indice della griglia è stato rifatto nella forma coprente.
        let grid: String = db
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='assets_grid'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(grid.contains("trashed_at, hidden, is_component"), "{grid}");
        assert_eq!(db.grid(Filter::All).unwrap().len(), 50);
        // Riaprendo non si rifà nulla.
        drop(db);
        Db::open(&path).unwrap();
    }

    /// Misura (cargo test -- --ignored --nocapture catalog_size): dimensione
    /// di un catalogo v3 sintetico prima e dopo la migrazione e la compattazione,
    /// e la tabella delle sorgenti con e senza rowid.
    #[test]
    #[ignore]
    fn catalog_size_report() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        let n = 20_000;
        v3_catalog(&path, n);
        let size = |p: &Path| std::fs::metadata(p).unwrap().len() as f64 / 1e6;
        let v3 = size(&path);
        let db = Db::open(&path).unwrap();
        db.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let migrated = size(&path);
        let free: i64 = db
            .conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        let pages: i64 = db
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        let auto = db.vacuum_if_fragmented().unwrap();
        let vacuumed = size(&path);
        eprintln!("catalogo sintetico ({n} elementi, {n} sorgenti, {n} volti): v3 {v3:.2} MB, migrato {migrated:.2} MB ({free}/{pages} pagine libere, compattazione automatica: {auto}), compattato {vacuumed:.2} MB");
        // Sorgenti: con rowid (com'è) e senza, con l'indice per elemento.
        for without in [false, true] {
            let p = dir.path().join(format!("sm-{without}.db"));
            let c = Connection::open(&p).unwrap();
            c.execute_batch(&format!(
                "CREATE TABLE source_map (source TEXT NOT NULL, source_id TEXT NOT NULL, asset_id INTEGER NOT NULL,
                   PRIMARY KEY (source, source_id)){};
                 CREATE INDEX source_map_asset ON source_map(asset_id);
                 ATTACH '{}' AS m; INSERT INTO source_map SELECT * FROM m.source_map; DETACH m; VACUUM;",
                if without { " WITHOUT ROWID" } else { "" },
                path.display()
            ))
            .unwrap();
            drop(c);
            eprintln!(
                "source_map {}: {:.2} MB",
                if without {
                    "WITHOUT ROWID"
                } else {
                    "con rowid"
                },
                size(&p)
            );
        }
    }

    #[test]
    fn fragmented_catalog_is_compacted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        let db = Db::open(&path).unwrap();
        assert!(
            !db.vacuum_if_fragmented().unwrap(),
            "catalogo piccolo: niente da fare"
        );
        db.conn.execute_batch("CREATE TABLE ingombro(x BLOB); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 2000) INSERT INTO ingombro SELECT randomblob(2000) FROM n; PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        assert!(!db.vacuum_if_fragmented().unwrap(), "nessuna pagina libera");
        db.conn
            .execute_batch("DELETE FROM ingombro; PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let before = std::fs::metadata(&path).unwrap().len();
        assert!(db.vacuum_if_fragmented().unwrap());
        assert!(std::fs::metadata(&path).unwrap().len() < before / 4);
    }

    #[test]
    fn backups_keep_two_per_label_and_never_manual_ones() {
        let dir = tempfile::tempdir().unwrap();
        let names = [
            "library-20240101-000000-prima-dell-import.db",
            "library-20240102-000000-prima-dell-import.db",
            "library-20240103-000000-prima-dell-import.db",
            "library-20240101-000000-prima-della-v2.db",
            "library-20240201-000000-prima-della-v3.db",
            "library-20240301-000000-prima-della-v4.db",
            "library-20240101-000000-giornaliero.db",
            "library-20240102-000000-giornaliero.db",
            "library-20240103-000000-giornaliero.db",
            "library-20240104-000000-automatico.db",
            "library-20240105-000000-automatico.db",
            "library-20240101-000000-manuale.db",
            "library-20240102-000000-manuale.db",
            "library-20240103-000000-manuale.db",
            "library-20240104-000000-manuale.db",
            "altro-file.db",
        ];
        for n in names {
            std::fs::write(dir.path().join(n), b"x").unwrap();
        }
        prune_backups(dir.path());
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "altro-file.db",
                "library-20240101-000000-manuale.db",
                "library-20240102-000000-manuale.db",
                "library-20240102-000000-prima-dell-import.db",
                // I vecchi giornalieri contano con gli automatici (3).
                "library-20240103-000000-giornaliero.db",
                "library-20240103-000000-manuale.db",
                "library-20240103-000000-prima-dell-import.db",
                "library-20240104-000000-automatico.db",
                "library-20240104-000000-manuale.db",
                "library-20240105-000000-automatico.db",
                "library-20240201-000000-prima-della-v3.db",
                "library-20240301-000000-prima-della-v4.db",
            ]
        );
    }

    #[test]
    fn pruned_backups_take_their_sidecars_and_old_temps_go() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let old = "library-20240101-000000-automatico.db";
        let kept = [
            "library-20240102-000000-automatico.db",
            "library-20240103-000000-automatico.db",
            "library-20240104-000000-automatico.db",
        ];
        for n in kept.iter().chain([&old]) {
            for ext in ["", "-wal", "-shm"] {
                std::fs::write(d.join(format!("{n}{ext}")), b"x").unwrap();
            }
        }
        // File temporanei: quelli vecchi (operazioni interrotte) si tolgono,
        // quelli recenti (forse in corso) restano.
        let stale = [".library-1.tmp", "library.db-wal.ripristino.tmp"];
        let fresh = [".library-2.tmp", "library.db.ripristino.tmp"];
        let past = std::time::SystemTime::now() - BACKUP_TEMP_STALE * 2;
        for n in stale.iter().chain(&fresh) {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        for n in stale {
            std::fs::File::options()
                .write(true)
                .open(d.join(n))
                .unwrap()
                .set_modified(past)
                .unwrap();
        }
        prune_backups(d);
        for ext in ["", "-wal", "-shm"] {
            assert!(!d.join(format!("{old}{ext}")).exists(), "{old}{ext}");
            for n in kept {
                assert!(d.join(format!("{n}{ext}")).exists(), "{n}{ext}");
            }
        }
        for n in stale {
            assert!(!d.join(n).exists(), "{n}");
        }
        for n in fresh {
            assert!(d.join(n).exists(), "{n}");
        }
    }

    #[test]
    fn invalid_schema_versions_mean_a_damaged_catalog() {
        for bad in ["'0'", "'-3'", "'abc'", "X'00'", "1.5"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("library.db");
            Db::open(&path)
                .unwrap()
                .conn
                .execute(
                    &format!("UPDATE meta SET value={bad} WHERE key='schema_version'"),
                    [],
                )
                .unwrap();
            assert!(Db::open(&path).is_err(), "{bad}");
        }
        // Scritto come numero o come testo: valido.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        Db::open(&path)
            .unwrap()
            .conn
            .execute(
                &format!("UPDATE meta SET value={SCHEMA_VERSION} WHERE key='schema_version'"),
                [],
            )
            .unwrap();
        Db::open(&path).unwrap();
    }

    #[test]
    fn unknown_damage_kinds_are_unreadable_not_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let h = "ab".repeat(32);
        db.insert_blob_test(&h, "raw", 4, 4).unwrap();
        // Un tipo scritto da una versione futura: nessun vincolo lo rifiuta.
        db.conn
            .execute(
                "INSERT INTO damaged(hash, kind, found_at) VALUES (?1, 'futuro', 1)",
                [&h],
            )
            .unwrap();
        assert_eq!(
            db.blob_known(&h).unwrap().unwrap().damaged,
            Some(Damage::Unreadable)
        );
        assert_eq!(
            db.damaged_hashes().unwrap(),
            [(h.clone(), Damage::Unreadable)]
        );
        // Una voce senza il suo originale nel catalogo non si elenca.
        db.conn
            .execute(
                "INSERT INTO damaged(hash, kind, found_at) VALUES (?1, 'corrupt', 1)",
                [&"cd".repeat(32)],
            )
            .unwrap();
        assert_eq!(db.damaged_hashes().unwrap().len(), 1);
    }

    #[test]
    fn cache_gen_only_grows() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(db.cache_gen().unwrap(), 0);
        assert_eq!(db.bump_cache_gen(0).unwrap(), 1);
        assert_eq!(
            db.bump_cache_gen(10).unwrap(),
            11,
            "mai sotto quello di prima di un ripristino"
        );
        assert_eq!(db.bump_cache_gen(3).unwrap(), 12);
    }

    #[test]
    fn written_blob_updates_codec_and_failed_import_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.insert_blob("h", Codec::Raw, 10, 10, false).unwrap();
        db.insert_blob("h", Codec::Zstd, 10, 4, false).unwrap();
        assert_eq!(
            db.blob_codec("h").unwrap(),
            Some(Codec::Raw),
            "già noto e non riscritto: resta com'è"
        );
        db.insert_blob("h", Codec::Zstd, 10, 4, true).unwrap();
        assert_eq!(
            db.blob_codec("h").unwrap(),
            Some(Codec::Zstd),
            "riscritto: vale il nuovo codec"
        );

        let mk = |h: &str| NewAsset {
            hash: h.into(),
            kind: "image".into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        db.insert_blob("v", Codec::Raw, 1, 1, true).unwrap();
        let (a, _) = db.insert_asset(&mk("h"), 0).unwrap();
        let (v, _) = db.insert_asset(&mk("v"), 0).unwrap();
        db.link_live(a, v).unwrap();
        db.map_source("folder", "/x/a.jpg", a).unwrap();
        db.forget_failed_import("v", 0).unwrap();
        assert!(db.asset(v).unwrap().is_none() && db.blob_codec("v").unwrap().is_none());
        assert_eq!(db.asset(a).unwrap().unwrap().live_video_id, None);
        db.forget_failed_import("h", 0).unwrap();
        assert!(
            db.source_asset("folder", "/x/a.jpg").unwrap().is_none(),
            "un nuovo import lo riprova"
        );
        db.insert_blob("n", Codec::Raw, 1, 1, true).unwrap();
        assert!(
            db.insert_asset(&mk("n"), 0).unwrap().0 > v,
            "id non riusati"
        );
    }

    #[test]
    fn trash_restore_and_render_components() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let mk = |h: &str| NewAsset {
            hash: h.into(),
            kind: "image".into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        for h in ["a", "b", "c"] {
            db.insert_blob(h, Codec::Raw, 1, 1, true).unwrap();
        }
        let (a, _) = db.insert_asset(&mk("a"), 0).unwrap();
        db.trash(&[a], Some(1)).unwrap();
        assert!(db.restore_from_trash(a).unwrap());
        assert!(
            !db.restore_from_trash(a).unwrap(),
            "non era più nel cestino"
        );
        assert!(db.trashed_ids(None).unwrap().is_empty());
        // Render importata solo come modifica: diventa parte della foto.
        let (b, _) = db.insert_asset(&mk("b"), 0).unwrap();
        db.map_source("applephotos", "U1#edit", b).unwrap();
        assert!(db.mark_render_component(b).unwrap());
        // Stesso file già importato da una cartella: resta un elemento a sé.
        let (c, _) = db.insert_asset(&mk("c"), 0).unwrap();
        db.map_source("folder", "/foto/c.jpg", c).unwrap();
        db.map_source("applephotos", "U2#edit", c).unwrap();
        assert!(!db.mark_render_component(c).unwrap());
        assert_eq!(
            db.grid(Filter::All)
                .unwrap()
                .iter()
                .map(|g| g.0)
                .collect::<Vec<_>>(),
            [c, a]
        );
    }

    #[test]
    fn person_edits_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let p = db.person_by_name("Anna", 0).unwrap();
        let before = db.person_edits();
        db.name_person(p, Some("Anna B")).unwrap();
        assert_eq!(db.person_edits(), before + 1);
    }

    fn v1_catalog(path: &Path) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(
            "ALTER TABLE assets ADD COLUMN adj_ver INTEGER NOT NULL DEFAULT 0;
             INSERT INTO meta VALUES ('schema_version','1');
             INSERT INTO blobs VALUES ('h1','raw',1,1), ('h2','raw',1,1);
             INSERT INTO assets(id,hash,kind,filename,ext,taken_at,imported_at,make,model,title)
               VALUES (1,'h1','image','IMG_0042.JPG','jpg',1692000000,0,'Canon','EOS R6','Tramonto a Positano');
             INSERT INTO assets(id,hash,kind,filename,ext,taken_at,imported_at)
               VALUES (2,'h2','image','IMG_0043.PNG','png',1700000000,0);
             INSERT INTO albums(id,name,created_at) VALUES (1,'Vacanze Costiera',0);
             INSERT INTO album_assets(album_id,asset_id) VALUES (1,1);",
        )
        .unwrap();
    }

    #[test]
    fn migration_from_v1_backs_up_and_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        v1_catalog(&path);
        let db = Db::open(&path).unwrap();
        let v: String = db
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION.to_string());
        let backups: Vec<_> = std::fs::read_dir(backup_dir(&path))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(backups.len(), 1, "un backup prima della migrazione");
        assert!(backups[0]
            .file_name()
            .to_string_lossy()
            .contains(&format!("prima-della-v{SCHEMA_VERSION}")));
        // Il backup è il catalogo v1, apribile.
        let old = Db::open_reader(&backups[0].path()).unwrap();
        let ov: String = old
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ov, "1");
        // Screenshot riconosciuto dal PNG senza fotocamera.
        assert_eq!(
            db.grid(Filter::Screenshots)
                .unwrap()
                .iter()
                .map(|g| g.0)
                .collect::<Vec<_>>(),
            [2]
        );
        // Ricerca su dati già presenti.
        let ids = |q: &str| {
            db.search(q)
                .unwrap()
                .iter()
                .map(|g| g.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("positano"), [1]);
        assert_eq!(ids("canon"), [1]);
        assert_eq!(ids("costiera"), [1], "nome dell'album");
        assert_eq!(ids("img_004"), [2, 1]);
        assert_eq!(ids("tramonto 2023"), [1]);
        assert_eq!(ids("tramonto 2022"), Vec::<i64>::new());
        assert_eq!(ids("agosto"), [1]);
        for m in [
            "August",
            "aug",
            "août",
            "aout",
            "Agosto",
            "серпень",
            "серпня",
            "август",
            "августа",
        ] {
            assert_eq!(ids(m), [1], "mese «{m}»");
        }
        assert_eq!(ids("août 2022"), Vec::<i64>::new());
        assert_eq!(ids("screenshot"), [2]);
        assert_eq!(ids("Screenshots"), [2]);
        assert_eq!(
            ids("\"*) OR"),
            Vec::<i64>::new(),
            "la sintassi FTS dell'utente non rompe la query"
        );
        // Riaprire non rifà la migrazione né altri backup.
        drop(db);
        Db::open(&path).unwrap();
        assert_eq!(std::fs::read_dir(backup_dir(&path)).unwrap().count(), 1);
    }

    #[test]
    fn search_follows_edits_and_new_items() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.insert_blob_test("h1", "raw", 1, 1).unwrap();
        let a = NewAsset {
            hash: "h1".into(),
            kind: "image".into(),
            filename: "DSC_1.JPG".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        let (id, _) = db.insert_asset(&a, 0).unwrap();
        assert_eq!(db.search("dsc").unwrap().len(), 1);
        db.set_text(id, Some("Compleanno di Anna"), Some("torta"))
            .unwrap();
        assert_eq!(db.search("anna").unwrap().len(), 1);
        assert_eq!(db.search("torta").unwrap().len(), 1);
        db.set_text(id, None, None).unwrap();
        assert!(db.search("anna").unwrap().is_empty());
        db.conn
            .execute("UPDATE assets SET trashed_at=1 WHERE id=?1", [id])
            .unwrap();
        assert!(
            db.search("dsc").unwrap().is_empty(),
            "il cestino non compare nella ricerca"
        );
    }

    #[test]
    fn screenshot_heuristics() {
        assert!(looks_like_screenshot(
            "Schermata 2024-01-02 alle 10.00.00.png",
            "png",
            None,
            None
        ));
        assert!(looks_like_screenshot(
            "Screenshot_20240101-101010.jpg",
            "jpg",
            None,
            None
        ));
        assert!(looks_like_screenshot("IMG_0001.PNG", "png", None, None));
        assert!(looks_like_screenshot(
            "IMG_0001.JPG",
            "jpg",
            Some("Apple"),
            Some("Screenshot")
        ));
        assert!(!looks_like_screenshot(
            "IMG_0001.JPG",
            "jpg",
            Some("Apple"),
            None
        ));
        assert!(!looks_like_screenshot(
            "logo.png",
            "png",
            Some("Canon"),
            None
        ));
    }

    #[test]
    fn folders_covers_and_original_version() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let folder = db.create_album("Viaggi", None, true, 0, None).unwrap();
        let sub = db
            .create_album("Europa", Some(folder), true, 0, None)
            .unwrap();
        let al = db
            .create_album("Parigi", Some(sub), false, 0, None)
            .unwrap();
        assert!(
            db.move_album(folder, Some(sub)).is_err(),
            "una cartella non va dentro se stessa"
        );
        assert!(
            db.move_album(sub, Some(al)).is_err(),
            "solo dentro una cartella"
        );
        db.move_album(al, Some(folder)).unwrap();
        // Eliminando una cartella il contenuto sale di livello.
        db.delete_album(folder).unwrap();
        let list = db.albums().unwrap();
        assert_eq!(list.iter().find(|a| a.id == al).unwrap().parent_id, None);
        assert_eq!(list.iter().find(|a| a.id == sub).unwrap().parent_id, None);

        db.insert_blob_test("o", "raw", 1, 1).unwrap();
        db.insert_blob_test("e", "raw", 1, 1).unwrap();
        let mk = |h: &str, t: i64| NewAsset {
            hash: h.into(),
            kind: "image".into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: t,
            ..Default::default()
        };
        let (a, _) = db.insert_asset(&mk("o", 10), 0).unwrap();
        db.insert_blob_test("o2", "raw", 1, 1).unwrap();
        let (b, _) = db.insert_asset(&mk("o2", 20), 0).unwrap();
        db.add_to_album(al, &[a, b]).unwrap();
        let cover = |db: &Db| {
            db.albums()
                .unwrap()
                .into_iter()
                .find(|x| x.id == al)
                .unwrap()
                .cover
        };
        assert_eq!(cover(&db), Some(b), "di base la più recente");
        db.set_album_cover(al, Some(a)).unwrap();
        assert_eq!(cover(&db), Some(a));
        db.trash(&[a], Some(1)).unwrap();
        assert_eq!(
            cover(&db),
            Some(b),
            "copertina nel cestino: si torna alla più recente"
        );

        // Ordinamento: per data e personalizzato.
        db.trash(&[a], None).unwrap();
        let order = |db: &Db| {
            db.grid(Filter::Album(al))
                .unwrap()
                .iter()
                .map(|g| g.0)
                .collect::<Vec<_>>()
        };
        db.set_album_sort(al, AlbumSort::Oldest).unwrap();
        assert_eq!(order(&db), vec![a, b]);
        db.reorder_album(al, &[b], Some(a)).unwrap();
        assert_eq!(order(&db), vec![b, a]);
        assert_eq!(db.album_sort(al).unwrap(), AlbumSort::Manual);
        db.reorder_album(al, &[b], None).unwrap();
        assert_eq!(order(&db), vec![a, b]);

        db.set_edited(b, "e", "jpg").unwrap();
        assert_eq!(
            db.asset(b).unwrap().unwrap().edited_hash.as_deref(),
            Some("e")
        );
        db.set_use_original(b, true).unwrap();
        let d = db.asset(b).unwrap().unwrap();
        assert!(d.edited_hash.is_none() && d.has_apple_edit);
    }

    #[test]
    fn newer_catalog_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        Db::open(&path)
            .unwrap()
            .conn
            .execute("UPDATE meta SET value='99' WHERE key='schema_version'", [])
            .unwrap();
        assert!(Db::open(&path).is_err());
    }

    #[test]
    fn newer_catalog_is_refused_before_touching_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        // Catalogo di una versione futura con tabelle diverse: lo schema di
        // base non deve nemmeno provare a crearsi (fallirebbe con un errore
        // incomprensibile, o lo modificherebbe).
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO meta VALUES ('schema_version', '99');
             CREATE TABLE assets(altro TEXT);",
        )
        .unwrap();
        drop(c);
        let err = Db::open(&path).err().expect("rifiutato").to_string();
        assert_eq!(err, tr!(LibraryTooNew));
        let c = Connection::open(&path).unwrap();
        let blobs: bool = c
            .prepare("SELECT 1 FROM sqlite_master WHERE name='blobs'")
            .unwrap()
            .exists([])
            .unwrap();
        assert!(!blobs, "catalogo non toccato");
    }

    #[test]
    fn failed_import_takes_its_parts_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let mk = |h: &str, k: &str| NewAsset {
            hash: h.into(),
            kind: k.into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        for h in ["foto", "clip", "render", "altra"] {
            db.insert_blob_test(h, "raw", 1, 1).unwrap();
        }
        let (foto, _) = db.insert_asset(&mk("foto", "image"), 0).unwrap();
        let (clip, _) = db.insert_asset(&mk("clip", "video"), 0).unwrap();
        let (render, _) = db.insert_asset(&mk("render", "image"), 0).unwrap();
        let (altra, _) = db.insert_asset(&mk("altra", "image"), 0).unwrap();
        db.link_live(foto, clip).unwrap();
        db.set_edited(foto, "render", "jpg").unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [render])
            .unwrap();
        db.forget_failed_import("foto", 0).unwrap();
        for id in [foto, clip, render] {
            assert!(
                db.asset(id).unwrap().is_none(),
                "{id} resta invisibile nel catalogo"
            );
        }
        for h in ["foto", "clip", "render"] {
            assert!(db.blob_codec(h).unwrap().is_none(), "{h}");
        }
        assert!(db.asset(altra).unwrap().is_some());
    }

    #[test]
    fn failed_import_spares_parts_that_were_already_there() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let h = |c: char| c.to_string().repeat(64);
        let mk = |x: &str, k: &str| NewAsset {
            hash: x.into(),
            kind: k.into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        for c in ['a', 'b', 'c', 'd'] {
            db.insert_blob_test(&h(c), "raw", 1, 1).unwrap();
        }
        // Importata prima: la foto `b` con il suo video Live `d`.
        let (vecchia, _) = db.insert_asset(&mk(&h('b'), "image"), 100).unwrap();
        let (vecchio_clip, _) = db.insert_asset(&mk(&h('d'), "video"), 100).unwrap();
        db.link_live(vecchia, vecchio_clip).unwrap();
        // Nuova: `a`, la cui modifica coincide con `b` (già nel catalogo), e
        // il suo video Live `c`. Lo stesso istante di import non conta: conta
        // l'id letto all'inizio dell'import.
        let start = db.last_asset_id().unwrap();
        let (foto, _) = db.insert_asset(&mk(&h('a'), "image"), 100).unwrap();
        let (clip, _) = db.insert_asset(&mk(&h('c'), "video"), 100).unwrap();
        db.link_live(foto, clip).unwrap();
        db.set_edited(foto, &h('b'), "jpg").unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [vecchia])
            .unwrap();
        db.record_verify(&[(h('a'), Damage::Corrupt)], &[], 0)
            .unwrap();
        db.forget_failed_import(&h('a'), start).unwrap();
        // Tolte le parti nuove e il segno di danno della foto tolta.
        for id in [foto, clip] {
            assert!(db.asset(id).unwrap().is_none());
        }
        assert!(
            db.blob_codec(&h('a')).unwrap().is_none() && db.blob_codec(&h('c')).unwrap().is_none()
        );
        assert!(db.damaged_hashes().unwrap().is_empty());
        // La foto che c'era già resta, di nuovo visibile, con il suo Live.
        let v = db.asset(vecchia).unwrap().expect("già importata: resta");
        assert_eq!(v.live_video_id, Some(vecchio_clip));
        let visible: i64 = db
            .conn
            .query_row(
                "SELECT is_component FROM assets WHERE id=?1",
                [vecchia],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(visible, 0);
        assert!(
            db.blob_codec(&h('b')).unwrap().is_some() && db.blob_codec(&h('d')).unwrap().is_some()
        );
    }

    /// Una parte già presente usata come modifica anche da un altro
    /// elemento resta una parte (invisibile nella griglia); i volti delle
    /// parti nuove escono con loro.
    #[test]
    fn failed_import_keeps_parts_still_used_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let mk = |x: &str| NewAsset {
            hash: x.into(),
            kind: "image".into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        for x in ["altra", "render", "nuova", "clip"] {
            db.insert_blob_test(x, "raw", 1, 1).unwrap();
        }
        let (altra, _) = db.insert_asset(&mk("altra"), 0).unwrap();
        let (render, _) = db.insert_asset(&mk("render"), 0).unwrap();
        db.set_edited(altra, "render", "jpg").unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [render])
            .unwrap();
        let start = db.last_asset_id().unwrap();
        let (nuova, _) = db.insert_asset(&mk("nuova"), 0).unwrap();
        let (clip, _) = db.insert_asset(&mk("clip"), 0).unwrap();
        db.set_edited(nuova, "render", "jpg").unwrap();
        db.link_live(nuova, clip).unwrap();
        db.conn
            .execute_batch(&format!(
                "INSERT INTO faces(asset_id, x, y, w, h, score, embedding) VALUES ({clip}, 0, 0, 1, 1, 1, x'0000');"
            ))
            .unwrap();
        let faces = db.forget_failed_import("nuova", start).unwrap();
        assert_eq!(faces.len(), 1, "il volto della clip nuova");
        assert!(db.asset(clip).unwrap().is_none());
        let comp: i64 = db
            .conn
            .query_row(
                "SELECT is_component FROM assets WHERE id=?1",
                [render],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(comp, 1, "ancora la modifica di un altro elemento");
        assert!(db.asset(altra).unwrap().is_some());
    }

    /// Una parte già presente usata solo da una parte nuova (il video Live
    /// di un render nuovo) torna visibile quando quella si toglie, anche se
    /// viene prima nell'elenco delle parti.
    #[test]
    fn failed_import_frees_old_parts_used_only_by_new_parts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let mk = |x: &str, k: &str| NewAsset {
            hash: x.into(),
            kind: k.into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        for x in ["clip", "nuova", "render"] {
            db.insert_blob_test(x, "raw", 1, 1).unwrap();
        }
        // Già presente, con l'id più basso: il video `clip`, nascosto.
        let (clip, _) = db.insert_asset(&mk("clip", "video"), 0).unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [clip])
            .unwrap();
        let start = db.last_asset_id().unwrap();
        // Nuove: la foto e il suo render, che ha `clip` come video Live.
        let (nuova, _) = db.insert_asset(&mk("nuova", "image"), 0).unwrap();
        let (render, _) = db.insert_asset(&mk("render", "image"), 0).unwrap();
        db.set_edited(nuova, "render", "jpg").unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [render])
            .unwrap();
        db.link_live(render, clip).unwrap();
        db.forget_failed_import("nuova", start).unwrap();
        assert!(db.asset(nuova).unwrap().is_none());
        assert!(db.asset(render).unwrap().is_none());
        let comp: i64 = db
            .conn
            .query_row("SELECT is_component FROM assets WHERE id=?1", [clip], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(comp, 0, "nessuno la usa più: torna visibile");
    }

    #[test]
    fn restored_trash_restarts_its_clock() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.insert_blob_test("h", "raw", 1, 1).unwrap();
        db.insert_blob_test("k", "raw", 1, 1).unwrap();
        let mk = |h: &str| NewAsset {
            hash: h.into(),
            kind: "image".into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        let (a, _) = db.insert_asset(&mk("h"), 0).unwrap();
        let (b, _) = db.insert_asset(&mk("k"), 0).unwrap();
        db.trash(&[a], Some(1)).unwrap();
        assert_eq!(db.refresh_trash_dates(5000).unwrap(), 1);
        let at = |id: i64| {
            db.conn
                .query_row("SELECT trashed_at FROM assets WHERE id=?1", [id], |r| {
                    r.get::<_, Option<i64>>(0)
                })
                .unwrap()
        };
        assert_eq!((at(a), at(b)), (Some(5000), None));
    }

    #[test]
    fn only_three_automatic_backups_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        for d in 1..=5 {
            for label in ["automatico", "manuale"] {
                std::fs::write(
                    dir.path()
                        .join(format!("library-2026010{d}-120000-{label}.db")),
                    b"x",
                )
                .unwrap();
            }
        }
        prune_backups(dir.path());
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let auto: Vec<_> = left
            .iter()
            .filter(|n| n.ends_with("-automatico.db"))
            .collect();
        assert_eq!(
            auto,
            [
                "library-20260103-120000-automatico.db",
                "library-20260104-120000-automatico.db",
                "library-20260105-120000-automatico.db"
            ]
        );
        assert_eq!(
            left.iter().filter(|n| n.ends_with("-manuale.db")).count(),
            5,
            "i manuali non si toccano"
        );
    }

    #[test]
    fn damaged_marks_follow_verification_and_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let h = "ab".repeat(32);
        db.insert_blob_test(&h, "raw", 4, 4).unwrap();
        db.record_verify(&[(h.clone(), Damage::Corrupt)], &[], 1)
            .unwrap();
        assert_eq!(
            db.blob_known(&h).unwrap().unwrap().damaged,
            Some(Damage::Corrupt)
        );
        assert_eq!(db.damaged_hashes().unwrap(), [(h.clone(), Damage::Corrupt)]);
        // Riscritto dall'import: non più rovinato.
        db.insert_blob(&h, Codec::Raw, 4, 4, true).unwrap();
        assert_eq!(db.blob_known(&h).unwrap().unwrap().damaged, None);
        db.record_verify(&[(h.clone(), Damage::Corrupt)], &[], 2)
            .unwrap();
        // Rovinato resta rovinato anche se poi risulta solo illeggibile.
        db.record_verify(&[(h.clone(), Damage::Unreadable)], &[], 3)
            .unwrap();
        assert_eq!(db.damaged_hashes().unwrap(), [(h.clone(), Damage::Corrupt)]);
        db.record_verify(&[], std::slice::from_ref(&h), 4).unwrap();
        assert!(
            db.damaged_hashes().unwrap().is_empty(),
            "integro alla verifica successiva"
        );
        // Illeggibile (disco scollegato): un tipo a sé.
        db.record_verify(&[(h.clone(), Damage::Unreadable)], &[], 5)
            .unwrap();
        assert_eq!(
            db.blob_known(&h).unwrap().unwrap().damaged,
            Some(Damage::Unreadable)
        );
        // Un blob uscito dal catalogo durante la verifica non si segna.
        let gone = "cd".repeat(32);
        assert_eq!(
            db.record_verify(&[(gone.clone(), Damage::Corrupt)], &[], 6)
                .unwrap(),
            [gone]
        );
        assert_eq!(db.damaged_hashes().unwrap().len(), 1);
    }

    #[test]
    fn invalid_hashes_in_the_catalog_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let good = "0f".repeat(32);
        for h in ["../../etc/passwd", "/tmp/x", "a", &good] {
            db.add_pending_delete(h).unwrap();
            db.conn
                .execute(
                    "INSERT INTO damaged(hash, kind, found_at) VALUES (?1, 'corrupt', 1)",
                    [h],
                )
                .unwrap();
            db.conn.execute("INSERT INTO blobs(hash, codec, orig_size, stored_size) VALUES (?1, 'raw', 1, 1)", [h]).unwrap();
        }
        assert_eq!(db.pending_deletes().unwrap(), std::slice::from_ref(&good));
        assert_eq!(
            db.damaged_hashes().unwrap(),
            [(good.clone(), Damage::Corrupt)]
        );
        assert_eq!(db.blobs().unwrap(), [(good, "raw".to_string())]);
    }

    #[test]
    fn mmap_only_on_the_boot_volume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let db = Db::open(&path).unwrap();
        let mmap: i64 = db
            .conn
            .query_row("PRAGMA mmap_size", [], |r| r.get(0))
            .unwrap();
        let cache: i64 = db
            .conn
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .unwrap();
        let expected = if crate::store::on_boot_volume(&path) {
            (MMAP_SIZE, CACHE_KIB_BOOT)
        } else {
            (0, CACHE_KIB_OTHER)
        };
        assert_eq!((mmap, -cache), expected);
        // Fuori dal disco di avvio la cache compensa l'assenza di mmap, ma
        // solo per la connessione di scrittura: i lettori restano piccoli.
        const _: () = assert!(CACHE_KIB_OTHER > CACHE_KIB_BOOT);
        const _: () = assert!(CACHE_KIB_READER <= CACHE_KIB_BOOT);
        let reader = Db::open_reader(&path).unwrap();
        let cache: i64 = reader
            .conn
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .unwrap();
        assert_eq!(-cache, CACHE_KIB_READER);
    }

    #[test]
    fn ids_are_never_reused_after_purge() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let mk = |h: &str| NewAsset {
            hash: h.into(),
            kind: "image".into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        db.insert_blob_test("h1", "raw", 1, 1).unwrap();
        db.insert_blob_test("h2", "raw", 1, 1).unwrap();
        let (a, _) = db.insert_asset(&mk("h1"), 0).unwrap();
        db.trash(&[a], Some(1)).unwrap();
        db.purge(&[a]).unwrap();
        let (b, _) = db.insert_asset(&mk("h2"), 0).unwrap();
        assert!(b > a, "id {b} riusato dopo il purge di {a}");
    }

    #[test]
    fn hidden_items_stay_out_of_favorites_albums_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.insert_blob_test("h1", "raw", 10, 10).unwrap();
        let a = NewAsset {
            hash: "h1".into(),
            kind: "image".into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            favorite: true,
            ..Default::default()
        };
        let (id, _) = db.insert_asset(&a, 0).unwrap();
        let al = db.create_album("Mare", None, false, 0, None).unwrap();
        db.add_to_album(al, &[id]).unwrap();
        db.conn
            .execute("UPDATE assets SET hidden=1 WHERE id=?1", [id])
            .unwrap();
        assert!(db.grid(Filter::Favorites).unwrap().is_empty());
        assert!(db.grid(Filter::Album(al)).unwrap().is_empty());
        let album = db
            .albums()
            .unwrap()
            .into_iter()
            .find(|x| x.id == al)
            .unwrap();
        assert_eq!((album.count, album.cover), (0, None));
        assert_eq!(db.stats().unwrap().assets, 0);
        assert_eq!(db.grid(Filter::Hidden).unwrap().len(), 1);
    }

    /// Piano di esecuzione di una query (le righe "detail" di EXPLAIN QUERY PLAN).
    fn plan(db: &Db, sql: &str) -> String {
        let mut st = db
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let v: Vec<String> = st
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        v.join(" | ")
    }

    #[test]
    fn migration_v4_indexes_are_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        v1_catalog(&path);
        let db = Db::open(&path).unwrap();
        let has = |name: &str| {
            db.conn
                .prepare("SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1")
                .unwrap()
                .exists([name])
                .unwrap()
        };
        for i in [
            "assets_live",
            "assets_edited",
            "source_map_asset",
            "assets_faces_todo",
            "faces_person_cov",
            "assets_raw",
            "assets_hidden",
            "assets_trash",
            "assets_geo",
        ] {
            assert!(has(i), "manca l'indice {i}");
        }
        assert!(!has("faces_person"), "sostituito da quello coprente");
        let cases = [
            ("SELECT id FROM assets WHERE live_video_id IN (1,2)", "assets_live"),
            ("SELECT id FROM assets WHERE edited_hash = 'x'", "assets_edited"),
            ("SELECT source, source_id FROM source_map WHERE asset_id IN (1,2)", "source_map_asset"),
            ("SELECT id FROM assets WHERE faces_ver = 0 AND kind != 'video' AND is_component = 0
               AND trashed_at IS NULL AND screenshot = 0 ORDER BY taken_at DESC LIMIT 64", "INDEX assets_faces_todo (faces_ver=?)"),
            ("SELECT COALESCE(SUM(faces_ver >= 1), 0), COUNT(*) FROM assets
               WHERE kind != 'video' AND is_component = 0 AND trashed_at IS NULL AND screenshot = 0", "COVERING INDEX assets_faces_todo"),
            ("SELECT f.asset_id FROM faces f WHERE f.person_id = 3", "COVERING INDEX faces_person_cov"),
            ("SELECT id FROM assets a WHERE a.trashed_at IS NULL AND a.hidden=0 AND a.kind='raw' ORDER BY a.taken_at DESC, a.id DESC", "assets_raw"),
            ("SELECT id FROM assets a WHERE a.trashed_at IS NULL AND a.hidden=1 ORDER BY a.taken_at DESC, a.id DESC", "assets_hidden"),
            ("SELECT id FROM assets a WHERE a.trashed_at IS NOT NULL ORDER BY a.trashed_at DESC", "assets_trash"),
            ("SELECT id, lat, lon FROM assets WHERE lat IS NOT NULL AND trashed_at IS NULL AND hidden=0 AND is_component=0", "COVERING INDEX assets_geo"),
            ("SELECT COUNT(*) FROM assets WHERE kind='raw' AND trashed_at IS NULL AND hidden=0", "COVERING INDEX assets_raw"),
            ("SELECT COUNT(*), SUM(kind='image') FROM assets WHERE trashed_at IS NULL AND hidden=0 AND is_component=0", "COVERING INDEX assets_grid"),
            ("SELECT a.id, a.taken_at, COALESCE(a.width,0), COALESCE(a.height,0), a.kind, a.favorite, a.live_video_id IS NOT NULL, a.adj_ver
               FROM assets a WHERE a.trashed_at IS NULL AND a.hidden=0 AND a.is_component=0 ORDER BY a.taken_at DESC, a.id DESC", "COVERING INDEX assets_grid"),
        ];
        let mut wrong = vec![];
        for (sql, want) in cases {
            let p = plan(&db, sql);
            if !p.contains(want) || p.contains("TEMP B-TREE") {
                wrong.push(format!("{sql}\n  piano: {p}\n  atteso: {want}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        let s = db.stats().unwrap();
        assert_eq!(
            (s.assets, s.photos, s.videos, s.raws, s.orig_bytes),
            (2, 2, 0, 0, 2)
        );
    }

    #[test]
    fn grid_binary_layout() {
        let items = vec![
            GridItem(7, 1_700_000_000, 10, 20, "raw", true, false, 3),
            GridItem(8, -5, 0, 0, "video", false, true, 70_000),
            GridItem(9, 0, 0, 0, "image", false, false, 0),
        ];
        let b = grid_bytes(&items).unwrap();
        assert_eq!(b.len(), 3 * GRID_RECORD);
        let rec = &b[..16];
        assert_eq!(
            f64::from_le_bytes(rec[0..8].try_into().unwrap()),
            1_700_000_000.0
        );
        assert_eq!(u32::from_le_bytes(rec[8..12].try_into().unwrap()), 7);
        assert_eq!(u16::from_le_bytes(rec[12..14].try_into().unwrap()), 3);
        assert_eq!(rec[14], 1 | 4, "RAW + preferito");
        assert_eq!(rec[15], 0);
        let rec = &b[16..32];
        assert_eq!(f64::from_le_bytes(rec[0..8].try_into().unwrap()), -5.0);
        assert_eq!(
            u16::from_le_bytes(rec[12..14].try_into().unwrap()),
            (70_000u32 & 0xffff) as u16
        );
        assert_eq!(rec[14], 2 | 8, "video + Live");
        assert_eq!(b[32 + 14], 0);
        assert!(
            grid_bytes(&[GridItem(1 << 33, 0, 0, 0, "image", false, false, 0)]).is_err(),
            "id oltre u32"
        );
    }

    #[test]
    fn remove_from_person_detaches_many_photos() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let mut ids = vec![];
        for h in ["a", "b", "c"] {
            db.insert_blob_test(h, "raw", 1, 1).unwrap();
            let a = NewAsset {
                hash: h.into(),
                kind: "image".into(),
                filename: "x.jpg".into(),
                ext: "jpg".into(),
                taken_at: 5,
                ..Default::default()
            };
            ids.push(db.insert_asset(&a, 0).unwrap().0);
        }
        let face = |v: f32| crate::faces::Face {
            rect: [0.1, 0.1, 0.2, 0.2],
            score: 0.9,
            embedding: vec![v, 1.0 - v],
        };
        let mut faces = vec![];
        for &id in &ids {
            faces.extend(db.save_faces(id, 1, &[face(1.0)]).unwrap().0);
        }
        let created = db.apply_clusters(&[], &[faces.clone()], 0).unwrap();
        let p = created[0];
        assert_eq!(db.grid(Filter::Person(p)).unwrap().len(), 3);
        assert_eq!(db.remove_from_person(p, &ids[..2]).unwrap(), 2);
        assert_eq!(
            db.grid(Filter::Person(p))
                .unwrap()
                .iter()
                .map(|g| g.0)
                .collect::<Vec<_>>(),
            [ids[2]]
        );
        // Staccati a mano: non tornano col raggruppamento, né sono "in attesa".
        assert!(db.unassigned_faces().unwrap().is_empty());
        assert_eq!(db.remove_from_person(p, &ids[2..]).unwrap(), 1);
        assert!(
            db.persons(1).unwrap().is_empty(),
            "persona senza nome e senza volti eliminata"
        );
        // Rianalisi: i volti automatici vecchi vengono restituiti (per i ritagli).
        let (_, removed) = db.save_faces(ids[0], 2, &[face(0.5)]).unwrap();
        assert!(removed.is_empty(), "i volti scelti a mano restano");
        db.conn.execute("UPDATE faces SET manual = 0", []).unwrap();
        let (new, removed) = db.save_faces(ids[0], 2, &[face(0.5)]).unwrap();
        assert_eq!(removed.len(), 2);
        assert_eq!(new.len(), 1);
    }

    /// Un import non riuscito il cui contenuto coincide con la modifica di
    /// un elemento che c'era già: si toglie solo l'elemento nuovo; il legame
    /// con la modifica e il blob restano.
    #[test]
    fn failed_import_never_unlinks_an_older_items_edit() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let h = |c: char| c.to_string().repeat(64);
        let mk = |x: &str| NewAsset {
            hash: x.into(),
            kind: "image".into(),
            filename: "a.jpg".into(),
            ext: "jpg".into(),
            taken_at: 5,
            ..Default::default()
        };
        for c in ['a', 'f'] {
            db.insert_blob_test(&h(c), "raw", 1, 1).unwrap();
        }
        let (vecchia, _) = db.insert_asset(&mk(&h('a')), 0).unwrap();
        db.set_edited(vecchia, &h('f'), "jpg").unwrap();
        let start = db.last_asset_id().unwrap();
        // Lo stesso contenuto della modifica, importato come elemento a sé.
        let (nuova, new) = db.insert_asset(&mk(&h('f')), 0).unwrap();
        assert!(new);
        db.record_verify(&[(h('f'), Damage::Corrupt)], &[], 0)
            .unwrap();
        db.forget_failed_import(&h('f'), start).unwrap();
        assert!(db.asset(nuova).unwrap().is_none(), "il nuovo si toglie");
        let v = db.asset(vecchia).unwrap().expect("il vecchio resta");
        assert_eq!(v.edited_hash.as_deref(), Some(h('f').as_str()));
        assert!(
            db.blob_codec(&h('f')).unwrap().is_some(),
            "blob ancora registrato"
        );
        assert!(db.blob_referenced(&h('f')).unwrap());
        assert_eq!(
            db.damaged_hashes().unwrap(),
            [(h('f'), Damage::Corrupt)],
            "ancora rovinato: il segno resta"
        );
        // Senza nessun altro che lo usi, invece, tutto se ne va.
        db.forget_failed_import(&h('a'), 0).unwrap();
        assert!(db.asset(vecchia).unwrap().is_none());
        assert!(!db.blob_referenced(&h('a')).unwrap());
    }

    /// Il backup prima di una migrazione chiede poco più del catalogo (la
    /// libreria deve aprirsi anche su un disco quasi pieno); se manca anche
    /// quello, un errore `NoSpace` che lo spiega.
    #[test]
    fn migration_backup_needs_little_space_and_explains_why() {
        let size = 1000;
        assert_eq!(backup_space_needed(size, BackupKind::Normal), 3000);
        assert_eq!(backup_space_needed(size, BackupKind::Migration), 1200);
        let need = |k| backup_space_needed(size, k);
        assert!(check_backup_space(
            need(BackupKind::Migration),
            Some(1500),
            BackupKind::Migration
        )
        .is_ok());
        assert!(
            check_backup_space(need(BackupKind::Normal), Some(1500), BackupKind::Normal).is_err()
        );
        assert!(
            check_backup_space(need(BackupKind::Migration), None, BackupKind::Migration).is_ok()
        );
        let e = check_backup_space(
            need(BackupKind::Migration),
            Some(1100),
            BackupKind::Migration,
        )
        .unwrap_err();
        assert_eq!(
            crate::error::kind_of(&e),
            Some(crate::error::ErrorKind::NoSpace)
        );
        let msg = format!("{e}");
        assert!(msg.contains("updated") && msg.contains("Free up"), "{msg}");
        let e = check_backup_space(need(BackupKind::Normal), Some(1100), BackupKind::Normal)
            .unwrap_err();
        assert!(!format!("{e}").contains("updated"));
    }
}
