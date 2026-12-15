//! SQLite catalog: metadata, albums (references only), source mapping.

use crate::store::{is_valid_hash, Codec, Damage, KnownBlob};
use crate::sync::MutexExt;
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
    taken_at      INTEGER NOT NULL,           -- seconds, "naive" local time
    tz_offset     INTEGER,                    -- seconds from UTC, if known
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
    live_video_id INTEGER REFERENCES assets(id),   -- Live Photo: photo -> clip
    is_component  INTEGER NOT NULL DEFAULT 0,      -- Live Photo clip, not in the grid
    edited_hash   TEXT REFERENCES blobs(hash),     -- imported edited version
    edited_ext    TEXT,
    adjustments   TEXT                             -- non-destructive edits (JSON)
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

-- Apple Photos items deleted permanently: a new import does not bring them back.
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

-- Originals the last verification found damaged ('corrupt': the content
-- does not match) or unreadable ('unreadable': disk error, disk
-- disconnected): a new import from the source checks them again and, if
-- needed, rewrites them. (Tables added without changing the version: older
-- versions ignore them.) No constraint on the values of `kind`: a future
-- version may add some; unknown ones are read as unreadable (see
-- `Damage::parse_or_unreadable`).
CREATE TABLE IF NOT EXISTS damaged (
    hash     TEXT PRIMARY KEY,
    kind     TEXT NOT NULL DEFAULT 'corrupt',
    found_at INTEGER NOT NULL
) WITHOUT ROWID;

-- Originals removed from the catalog whose file could not be deleted
-- (Windows: file open in another program): retried on opening.
CREATE TABLE IF NOT EXISTS pending_deletes (
    hash TEXT PRIMARY KEY
) WITHOUT ROWID;
"#;

/// Data for a new asset to insert.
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

/// Shooting data read from the file (also after the fact, for old catalogs).
#[derive(Debug, Clone, Default, Serialize)]
pub struct ShotInfo {
    pub iso: Option<u32>,
    pub exposure: Option<f64>,
    pub fnumber: Option<f64>,
    pub focal: Option<f64>,
}

/// Compact row for the grid (serialized as an array to keep it light).
#[derive(Debug, Clone, Serialize)]
pub struct GridItem(
    pub i64,          // id
    pub i64,          // taken_at
    pub u32,          // width
    pub u32,          // height
    pub &'static str, // kind
    pub bool,         // favorite
    pub bool,         // live photo
    pub u32,          // adjustments version (to invalidate thumbnails)
);

/// Bytes per item in the binary form of the grid (see [`grid_bytes`]).
pub const GRID_RECORD: usize = 16;

/// Grid in binary form for the UI: 16 bytes per item,
/// little-endian, no header. 0: f64 capture date (seconds);
/// 8: u32 id; 12: u16 adjustments version; 14: u8 flags (bits 0-1
/// kind: 0 photo, 1 RAW, 2 video; bit 2 favorite; bit 3 Live Photo); 15: 0.
/// Tens of thousands of items thus fit in a few hundred KB,
/// with no JSON to build and parse.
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
        // The version only serves to invalidate the cache: changing is enough.
        out.extend_from_slice(&(g.7 as u16).to_le_bytes());
        out.push(flags);
        out.push(0);
    }
    Ok(out)
}

/// Saved adjustments of an item with their version, for a write that
/// succeeds only if nobody changed them in the meantime.
#[derive(Debug, Clone)]
pub struct AdjState {
    /// The editor's JSON, `None` if there are none.
    pub json: Option<String>,
    /// `adj_ver`: grows at every change of the adjustments.
    pub ver: i64,
    pub trashed: bool,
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
    /// Shooting data has already been read from the file.
    pub exif_read: bool,
    /// An edited version exists in Apple Photos (even if the original is shown now).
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

/// Order of the photos in an album.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlbumSort {
    /// Most recent first, like the rest of the app.
    Newest,
    Oldest,
    /// Order chosen by the user (or Apple Photos' order at import).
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

/// Filter for the grid.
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

/// A recognized person (with or without a name).
#[derive(Debug, Clone, Serialize)]
pub struct Person {
    pub id: i64,
    pub name: Option<String>,
    /// Photos they appear in (visible).
    pub count: i64,
    /// Face to use as the image.
    pub face: i64,
}

/// A face in a photo, for the viewer.
#[derive(Debug, Clone, Serialize)]
pub struct FaceInfo {
    pub id: i64,
    /// x, y, width, height as fractions of the image.
    pub rect: [f64; 4],
    pub person_id: Option<i64>,
    pub name: Option<String>,
}

/// Face to cluster: (id, person, manual choice, vector).
#[cfg(test)]
pub type FaceVec = (i64, Option<i64>, bool, Vec<f32>);

pub struct Db {
    pub(crate) conn: Connection,
    /// Changes made by the user to people and faces from this connection
    /// (names, merges, corrections): face analysis redoes the full clustering
    /// only if any of them happened in the meantime.
    person_edits: std::cell::Cell<u64>,
}

/// Grid row (columns in the order of `GRID_COLS`), without allocating
/// a string for the kind on every row.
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

/// Columns read by [`grid_row`].
const GRID_COLS: &str = "a.id, a.taken_at, COALESCE(a.width,0), COALESCE(a.height,0), a.kind,
                         a.favorite, a.live_video_id IS NOT NULL, a.adj_ver";

/// Blob freed by a purge: (hash, bytes used on disk).
pub type FreedBlob = (String, u64);

/// Outcome of a permanent deletion in the catalog: the linked files must
/// then be deleted by the caller.
#[derive(Debug, Default)]
pub struct Purged {
    /// Items chosen and deleted (not the linked parts).
    pub ids: Vec<i64>,
    /// Blobs no longer used by anyone.
    pub freed: Vec<FreedBlob>,
    /// Faces deleted with the items, with their vector (cached crops to
    /// delete, in-memory clustering to update).
    pub faces: Vec<RemovedFace>,
}

/// Snapshot of the catalog to rebuild the face clustering
/// (see [`Db::face_cluster_snapshot`]).
pub struct FaceClusterSnapshot {
    pub sums: Vec<(i64, Vec<f32>)>,
    pub unassigned: Vec<(i64, Vec<f32>)>,
    /// Faces counted in `sums` or in `unassigned`.
    pub ids: std::collections::HashSet<i64>,
}

/// Face removed from the catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct RemovedFace {
    pub id: i64,
    /// Person it belonged to: its vector leaves that person's center
    /// in the in-memory clustering.
    pub person: Option<i64>,
    pub embedding: Vec<f32>,
}

/// Reads a deleted face from an `id, embedding, person_id` row.
fn removed_face(r: &rusqlite::Row) -> rusqlite::Result<RemovedFace> {
    Ok(RemovedFace {
        id: r.get(0)?,
        embedding: crate::faces::embedding_from_bytes(r.get_ref(1)?.as_blob()?),
        person: r.get(2)?,
    })
}

/// Key in `meta` of the UI cache counter.
const CACHE_GEN: &str = "cache_gen";

/// Memory-mapped I/O for catalog reads (only on the system disk).
const MMAP_SIZE: i64 = 268_435_456;

/// Page cache per connection, in KiB (negative SQLite value):
/// 32 MB in general (on the system disk there is also the memory map) and
/// for each reader; 128 MB only for the write connection off the
/// system disk, where every page not in cache is a disk read (with three
/// readers, 128 MB each would be half a GB).
const CACHE_KIB_BOOT: i64 = 32_768;
const CACHE_KIB_OTHER: i64 = 131_072;
const CACHE_KIB_READER: i64 = 32_768;

/// Catalog format version this build can handle.
pub const SCHEMA_VERSION: i64 = 5;

/// Typical screenshot file names (macOS, iOS, Windows, Android, in
/// various languages). Case-insensitive comparison.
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

/// Screenshot detection from name, format and absence of a camera.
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

/// Catalog upgrades, one per version: index `i` goes from
/// version `i + 1` to `i + 2`. Only appended at the end, never modified.
const MIGRATIONS: &[&str] = &[
    // v2: shooting data, screenshots, free-text search.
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
    // v3: faces and people.
    r#"
    CREATE TABLE persons (
        id         INTEGER PRIMARY KEY,
        name       TEXT,
        hidden     INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE faces (
        -- AUTOINCREMENT: ids are not reused (cached crops are keyed by id).
        id        INTEGER PRIMARY KEY AUTOINCREMENT,
        asset_id  INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
        x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
        score     REAL NOT NULL,
        embedding BLOB NOT NULL,
        person_id INTEGER REFERENCES persons(id) ON DELETE SET NULL,
        -- 1 = choice made by the user: automatic grouping does not touch it.
        manual    INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX faces_asset ON faces(asset_id);
    CREATE INDEX faces_person ON faces(person_id);
    ALTER TABLE assets ADD COLUMN faces_ver INTEGER NOT NULL DEFAULT 0;
    "#,
    // v4: indexes for slow operations on large libraries.
    r#"
    -- Permanent deletion: lookup of linked parts and of sources
    -- (without an index each lookup scans the whole table).
    CREATE INDEX assets_live ON assets(live_video_id) WHERE live_video_id IS NOT NULL;
    CREATE INDEX assets_edited ON assets(edited_hash) WHERE edited_hash IS NOT NULL;
    -- Photos to scan for faces: same predicate as faces_pending/faces_progress.
    -- (SQLite uses a partial index only for queries whose WHERE implies
    -- the index WHERE; the filter columns are also index columns, so the
    -- queries are answered from the index alone.)
    CREATE INDEX assets_faces_todo ON assets(faces_ver, taken_at DESC, kind, trashed_at, is_component, screenshot)
        WHERE kind != 'video' AND is_component = 0 AND trashed_at IS NULL AND screenshot = 0;
    -- People: list, counts and cover face without reading the vectors.
    DROP INDEX IF EXISTS faces_person;
    CREATE INDEX faces_person_cov ON faces(person_id, asset_id, manual, score, w);
    -- Filtered views: RAW, hidden, trash.
    CREATE INDEX assets_raw ON assets(taken_at DESC, id DESC, trashed_at, hidden) WHERE kind = 'raw';
    CREATE INDEX assets_hidden ON assets(taken_at DESC, id DESC) WHERE hidden = 1;
    CREATE INDEX assets_trash ON assets(trashed_at DESC) WHERE trashed_at IS NOT NULL;
    -- Map: "covering" index with the same filter as the points query.
    DROP INDEX IF EXISTS assets_geo;
    CREATE INDEX assets_geo ON assets(lat, lon, trashed_at, hidden, is_component)
        WHERE lat IS NOT NULL AND trashed_at IS NULL AND hidden = 0 AND is_component = 0;
    -- Main grid: with trashed_at the index becomes truly covering.
    DROP INDEX IF EXISTS assets_grid;
    CREATE INDEX assets_grid ON assets(taken_at DESC, id DESC, width, height, kind,
        favorite, live_video_id, adj_ver, trashed_at, hidden, is_component) WHERE trashed_at IS NULL AND hidden=0 AND is_component=0;
    -- Sources and remembered deletions: the key is already the row; without
    -- rowid the texts (paths, UUIDs) are not stored twice.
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
    // v5: single schema for all 0.1.6 features (star ratings and
    // keywords, duplicates, smart albums, undo, memories and places).
    // Frozen since the 0.1.6 release: from then on fixes go
    // into a v6, never here.
    r#"
    -- Stars (0 = none, 1..5).
    ALTER TABLE assets ADD COLUMN rating INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN 0 AND 5);
    -- 64-bit perceptual fingerprints (pHash and dHash) for duplicates.
    ALTER TABLE assets ADD COLUMN phash INTEGER;
    ALTER TABLE assets ADD COLUMN dhash INTEGER;
    -- Version of the common analysis (pHash, place, ...) already done on the photo.
    ALTER TABLE assets ADD COLUMN analysis_ver INTEGER NOT NULL DEFAULT 0;
    -- Place from the offline gazetteer (GeoNames id) and country (ISO 3166-1 alpha-2).
    ALTER TABLE assets ADD COLUMN place_id INTEGER;
    ALTER TABLE assets ADD COLUMN country TEXT;
    -- Smart albums: rules in JSON; NULL = regular album.
    ALTER TABLE albums ADD COLUMN rules TEXT CHECK (rules IS NULL OR json_valid(rules));

    -- Hierarchical keywords (as in Lightroom: "Places|Italy|Rome"), at most
    -- 8 levels. Only the chosen keywords are linked to a photo: the
    -- ancestors enter the search by themselves (see `keyword_chain`).
    -- `name_key` is the lowercase name computed by the app (also for non-ASCII
    -- letters, which NOCASE does not compare): two siblings never share it.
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

    -- Pairs the user said are not duplicates (a < b).
    CREATE TABLE dup_ignored (
        a INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
        b INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
        PRIMARY KEY (a, b),
        CHECK (a < b)
    ) WITHOUT ROWID;
    CREATE INDEX dup_ignored_b ON dup_ignored(b);

    -- Undoable operations on the catalog (edits of several photos at once):
    -- JSON payload compressed with zstd; `undone` = 1 if undone (it can be
    -- redone). Reserved: not written yet (multi-photo editing, 0.1.13).
    -- `kind` says which operation it is, `fmt` the version of the payload
    -- format: a future version recognizes (or rejects) old ones.
    CREATE TABLE undo_log (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        created_at INTEGER NOT NULL,
        kind       TEXT NOT NULL,
        fmt        INTEGER NOT NULL DEFAULT 1,
        label      TEXT NOT NULL,
        payload    BLOB NOT NULL,
        undone     INTEGER NOT NULL DEFAULT 0
    );

    -- Memories and trips. `key` (kind, start day, place) stays the same when
    -- they are recomputed, so the user's choices (title, cover, hidden)
    -- survive.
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

    -- Partial index: queries must contain `rating > 0` to use it.
    CREATE INDEX assets_rating ON assets(rating, taken_at DESC) WHERE rating > 0;
    CREATE INDEX assets_place ON assets(place_id) WHERE place_id IS NOT NULL;
    CREATE INDEX assets_analysis ON assets(analysis_ver);

    -- Keyword with its ancestors (a1 = parent, up to 8 levels above) and the
    -- search text (names of the whole path, at most 8). `a8` only serves to
    -- detect a ninth level. No CTE: SQLite does not allow them in triggers.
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
    -- No cycles and nothing beyond 8 levels, not even when moving a branch
    -- with its descendants.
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
    -- After the move: a descendant that ended up on the ninth level aborts
    -- everything (before, none was there, so it comes from the moved branch).
    CREATE TRIGGER keywords_depth_upd AFTER UPDATE OF parent_id ON keywords
    WHEN new.parent_id IS NOT NULL AND new.parent_id IS NOT old.parent_id BEGIN
        SELECT RAISE(ABORT, 'keyword too deep')
        WHERE EXISTS (SELECT 1 FROM keyword_chain c WHERE c.a8 IS NOT NULL
            AND new.id IN (c.id, c.a1, c.a2, c.a3, c.a4, c.a5, c.a6, c.a7));
    END;

    -- Free-text search with keywords (all levels of the path, separated by
    -- spaces). `extra`: text added by future features (places, people)
    -- without rebuilding the table.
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
    -- Keyword text of a photo (with the ancestors), recomputed when the links,
    -- the name or the position of a keyword change. Bulk edits are best done
    -- per photo, in a single transaction: each link rewrites the photo's FTS
    -- row.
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
    -- Rename or move: the photos of the descendants change too.
    -- First the keywords touched (few rows), then their photos through the
    -- `asset_keywords_kw` index: never a read of all the links.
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

/// Index of the migration (in [`MIGRATIONS`]) after which face
/// vectors go from f32 to f16 (v4).
const MIGRATION_F16: usize = 2;

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::tune(&conn, path, true)?;
        // A catalog created by a newer version of PhotoApp could
        // have structures this one doesn't know: it must be refused before
        // touching it (not even the base tables or the journal mode).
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
        // The version must be an integer from 1 up: otherwise the
        // catalog is damaged (or tampered with) and no migrations are run.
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
        // Column added in 0.1.0 before migrations existed.
        let has_col = |c: &str| -> bool {
            conn.prepare("SELECT 1 FROM pragma_table_info('assets') WHERE name=?1")
                .and_then(|mut st| st.exists([c]))
                .unwrap_or(false)
        };
        if !has_col("adj_ver") {
            conn.execute_batch("ALTER TABLE assets ADD COLUMN adj_ver INTEGER NOT NULL DEFAULT 0")?;
        }
        if version < SCHEMA_VERSION {
            // Safety copy before touching the structure (not needed for
            // a freshly created catalog, which is empty). Space for the copy
            // plus a little is enough: on an almost full disk the library must
            // still be able to open (see `BackupKind::Migration`).
            if !fresh {
                backup_to_with(
                    &conn,
                    &backup_dir(path),
                    &format!("{BEFORE_MIGRATION_PREFIX}{SCHEMA_VERSION}"),
                    BackupKind::Migration,
                )?;
            }
            let db = Self::wrap(conn);
            // Temporary tables and sorts of the migrations (and of
            // compaction) on file: on large catalogs in memory they
            // would take hundreds of MB.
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
                // The migration rewrites many rows (shorter face vectors,
                // recreated tables): pages stay half empty without ending
                // up among the free ones. A compaction recovers them (~20%).
                // Optional: on an almost full disk it may fail, and the
                // migration is already committed; the catalog just stays a bit
                // larger.
                if !fresh {
                    // VACUUM in WAL mode passes the whole catalog through the WAL: it
                    // is brought back into the file right away and the WAL is emptied.
                    // Separate: even if VACUUM fails (disk full), the
                    // migration's WAL goes back into the file.
                    if let Err(e) = db.conn.execute_batch("VACUUM;") {
                        log::warn!("compaction after the migration failed: {e}");
                    }
                    if let Err(e) = db.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);") {
                        log::warn!("WAL not emptied after the migration: {e}");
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

    /// Stable library identifier (random UUID v4), created on the
    /// first open: the backup uses it to never write into another
    /// library's destination.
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

    /// New library identifier: for a backup copy opened as a
    /// library, which from then on is a library of its own, and the
    /// original's backup no longer writes into it.
    pub fn reset_library_id(&self) -> Result<String> {
        // In a transaction: never a catalog left without an identifier.
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM meta WHERE key='library_id'", [])?;
        self.ensure_library_id()?;
        tx.commit()?;
        self.library_id()
    }

    /// Library identifier (see [`Db::ensure_library_id`]).
    pub fn library_id(&self) -> Result<String> {
        self.meta_get("library_id")?
            .ok_or_else(|| anyhow::anyhow!("library_id missing"))
    }

    fn wrap(conn: Connection) -> Self {
        // macOS: WAL checkpoints (which make the catalog durable)
        // use F_FULLFSYNC, which also flushes the disk cache (a plain
        // fsync doesn't there). If the disk doesn't support it (some external
        // or network disks) SQLite falls back to fsync on its own.
        #[cfg(target_os = "macos")]
        if let Err(e) = conn.execute_batch("PRAGMA checkpoint_fullfsync = ON;") {
            log::warn!("checkpoint_fullfsync: {e}");
        }
        Self {
            conn,
            person_edits: std::cell::Cell::new(0),
        }
    }

    /// v4: face vectors from f32 to f16 (half the space; similarity
    /// changes by thousandths, well below the clustering threshold).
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

    /// Makes everything committed so far durable (end of an
    /// import, before deleting files after a permanent deletion): with
    /// `synchronous = NORMAL` WAL commits don't reach the disk right away.
    /// Full checkpoint; if a reader blocks it, the WAL is synced.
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

    /// Compacts the catalog if more than a fifth of the pages are free (after
    /// large deletions or migrations). To be called on open, before
    /// any other activity. Returns true if it compacted.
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

    /// SQLite temporary data on file while the returned value lives,
    /// then back in memory (see [`TempOnDisk`]).
    fn temp_on_disk(&self) -> Result<TempOnDisk<'_>> {
        self.conn.execute_batch("PRAGMA temp_store = FILE;")?;
        Ok(TempOnDisk(&self.conn))
    }

    /// Brings the whole WAL back into the main file and empties it; error if a
    /// reader prevents it (the file alone would not be complete).
    pub fn checkpoint_truncate(&self) -> Result<()> {
        let busy: i64 = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        anyhow::ensure!(busy == 0, tr!(LibraryBusy));
        Ok(())
    }

    /// Counter used by the UI to invalidate cached images
    /// (appended to `media://` URLs).
    pub fn cache_gen(&self) -> Result<i64> {
        Ok(self
            .meta_get(CACHE_GEN)?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    /// Makes the cache counter change (permanent deletions,
    /// backup restore, rebuild): to at least `at_least`.
    pub fn bump_cache_gen(&self, at_least: i64) -> Result<i64> {
        let v = self.cache_gen()?.max(at_least) + 1;
        self.meta_set(CACHE_GEN, &v.to_string())?;
        Ok(v)
    }

    /// Runs any SQL command (only for tests and diagnostics).
    #[doc(hidden)]
    pub fn execute_raw(&self, sql: &str) -> Result<usize> {
        Ok(self.conn.execute(sql, [])?)
    }

    /// Compact, consistent copy of the catalog into `dest` (which must not
    /// exist). Works from a read-only connection too.
    pub fn vacuum_into(&self, dest: &Path) -> Result<()> {
        self.conn
            .execute("VACUUM INTO ?1", [dest.to_string_lossy()])?;
        crate::store::full_sync_path(dest)?;
        Ok(())
    }

    /// Consistent copy of the catalog into the backups folder (works even
    /// from a read-only connection, while the app is working).
    pub fn backup(&self, db_path: &Path, label: &str) -> Result<std::path::PathBuf> {
        backup_to(&self.conn, &backup_dir(db_path), label)
    }

    /// Read-only connection (WAL allows reads in parallel with
    /// writing): grid, details and thumbnails don't wait for imports.
    pub fn open_reader(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::tune(&conn, path, false)?;
        Ok(Self::wrap(conn))
    }

    /// Settings for every connection. Reading via mmap is faster, but
    /// if the disk is unplugged while the app is working an access to the
    /// mapped memory kills the process (SIGBUS): only on the system disk.
    /// On other volumes a larger page cache compensates. Note:
    /// even without mmap of the catalog SQLite still maps the `-shm` file
    /// of the WAL index (small), so the risk shrinks but doesn't
    /// disappear entirely. `writer`: the write connection (see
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

    /// Format version written in the catalog (`None` if there is none).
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

    /// Registers a blob. `written`: the file has just been written (also in
    /// place of a missing or damaged one): the catalog's codec and on-disk
    /// size must be updated, otherwise the existing row is kept.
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
            // Just written (and verified afterwards): no longer damaged.
            self.conn
                .prepare_cached("DELETE FROM damaged WHERE hash=?1")?
                .execute([hash])?;
        }
        Ok(())
    }

    /// Codec the catalog says the blob is stored with.
    pub fn blob_codec(&self, hash: &str) -> Result<Option<Codec>> {
        let c: Option<String> = self
            .conn
            .prepare_cached("SELECT codec FROM blobs WHERE hash=?1")?
            .query_row([hash], |r| r.get(0))
            .optional()?;
        c.map(|c| Codec::parse(&c)).transpose()
    }

    /// Codec and on-disk size of a blob, `None` if the catalog no longer
    /// knows it.
    pub fn blob_live(&self, hash: &str) -> Result<Option<(Codec, u64)>> {
        let r: Option<(String, i64)> = self
            .conn
            .prepare_cached("SELECT codec, stored_size FROM blobs WHERE hash=?1")?
            .query_row([hash], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        r.map(|(c, n)| Ok((Codec::parse(&c)?, n.max(0) as u64)))
            .transpose()
    }

    /// The catalog still uses this content: a row in `blobs`, or an
    /// item that has it as original or as edit. A file in
    /// `originals/` is deleted only if this is false (see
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

    /// What the catalog knows about a blob: codec, on-disk size and whether
    /// the last verification found it damaged (see [`KnownBlob`]).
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

    /// Outcome of a verification: `bad` damaged or unreadable (to recheck
    /// at the next import), `ok` verified intact. A blob that meanwhile
    /// left the catalog (permanent deletion or import cancelled
    /// during verification) is not marked: returns these hashes, to
    /// remove from the report. An original already marked damaged stays
    /// damaged even if this time it is only unreadable.
    pub fn record_verify(
        &self,
        bad: &[(String, Damage)],
        ok: &[String],
        now: i64,
    ) -> Result<Vec<String>> {
        self.atomic(|| {
            // A single statement for all the intact ones (there can be
            // hundreds of thousands).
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

    /// Originals marked by the last verification, with the damage kind (only
    /// valid hashes: see [`is_valid_hash`]).
    pub fn damaged_hashes(&self) -> Result<Vec<(String, Damage)>> {
        // Only blobs still in the catalog: a leftover mark of a removed blob
        // doesn't count.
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

    /// Remembers an original to delete whose file could not be deleted.
    pub fn add_pending_delete(&self, hash: &str) -> Result<()> {
        self.conn
            .prepare_cached("INSERT OR IGNORE INTO pending_deletes(hash) VALUES (?1)")?
            .execute([hash])?;
        Ok(())
    }

    /// Originals still to delete from disk. Rows with an invalid hash
    /// (tampered or damaged catalog) are ignored: never a path
    /// outside the archive.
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

    /// After restoring a backup: the deletions to retry recorded
    /// in the backup don't apply to the current catalog.
    pub fn clear_pending_deletes(&self) -> Result<()> {
        self.conn.execute("DELETE FROM pending_deletes", [])?;
        Ok(())
    }

    /// After restoring a backup: everything in the trash starts again
    /// from now, so the automatic cleanup (30 days) doesn't immediately delete the
    /// originals of items trashed long before the backup date.
    pub fn refresh_trash_dates(&self, now: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE assets SET trashed_at=?1 WHERE trashed_at IS NOT NULL",
            [now],
        )?)
    }

    /// Hash of an item's original.
    pub fn asset_hash(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT hash FROM assets WHERE id=?1")?
            .query_row([id], |r| r.get(0))
            .optional()?)
    }

    /// Takes out of the trash an item that is being re-imported (otherwise the
    /// automatic cleanup would delete it). True if it was in the trash.
    pub fn restore_from_trash(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "UPDATE assets SET trashed_at=NULL WHERE id=?1 AND trashed_at IS NOT NULL",
            )?
            .execute([id])?
            > 0)
    }

    /// Apple Photos edited render: becomes a part of the photo (outside
    /// the grid) only if no other source imported it as an item of its
    /// own (e.g. the same JPEG imported earlier from a folder).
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

    /// Highest id ever assigned to an item (even if later deleted):
    /// items created after reading it all have a greater id.
    pub fn last_asset_id(&self) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT MAX(COALESCE((SELECT MAX(id) FROM assets), 0),
               COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key='last_asset_id'), 0))",
            [],
            |r| r.get(0),
        )?)
    }

    /// Forgets a just-imported item whose original did not pass
    /// verification and could not be rewritten: item, source
    /// (so a new import retries it), blob, damage marks and references,
    /// all together.
    ///
    /// Its parts (edited render, Live clip of the photo and of the render,
    /// in the same order as `purge`) created by this same import (id
    /// greater than `created_after`, read with [`last_asset_id`](Self::last_asset_id)
    /// at the start of the import) are removed too (their sources with
    /// them, so a new import picks them up again): without the item they
    /// would stay invisible forever. Their files become orphans, recoverable. A
    /// part that already existed before (e.g. a video imported on its own and
    /// then paired as Live) is not deleted: it loses the link with the removed
    /// item and becomes an item of its own again, if nobody else still uses it as
    /// a part (Live clip or edit). Only rows born with this
    /// import are touched: if a pre-existing item uses the same content (as
    /// original or as edit), it, its link and the blob stay.
    /// Returns the deleted faces with their vector (crops and
    /// in-memory clustering to update).
    pub fn forget_failed_import(&self, hash: &str, created_after: i64) -> Result<Vec<RemovedFace>> {
        self.atomic(|| {
            let c = &self.conn;
            // Ids are not reused (as with permanent deletion).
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
            // Faces of the item and of the new parts (removed with them).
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
            // Only rows born with this import (id beyond `created_after`):
            // a pre-existing item using the same content (as
            // original or as edit) stays as it is, link included.
            c.execute("UPDATE assets SET live_video_id=NULL WHERE live_video_id IN (SELECT id FROM assets WHERE hash=?1 AND id > ?2)", params![hash, created_after])?;
            c.execute("UPDATE assets SET edited_hash=NULL, edited_ext=NULL WHERE edited_hash=?1 AND id > ?2", params![hash, created_after])?;
            c.execute("DELETE FROM assets WHERE hash=?1 AND id > ?2", params![hash, created_after])?;
            // Blob and damage mark are removed only if no remaining item
            // still uses that content: otherwise the blob stays registered
            // (and its file is not deleted, see `Library::delete_blob_if_unreferenced`).
            let used: bool = c
                .prepare_cached("SELECT 1 FROM assets WHERE hash=?1 OR edited_hash=?1")?
                .exists([hash])?;
            if !used {
                c.execute("DELETE FROM blobs WHERE hash=?1", [hash])?;
                c.execute("DELETE FROM damaged WHERE hash=?1", [hash])?;
            }
            // First all the new parts are removed, then the pre-existing ones
            // are reviewed: a pre-existing part used by a new
            // part (e.g. the Live video of a new render) becomes visible again
            // only after that one has been removed, whatever the order.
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
                // Already existed: it stays, with its links to other items
                // already present (e.g. the Live video of a photo used as an
                // edit). It becomes visible again only if nobody else uses it as a
                // part.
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

    /// Inserts the asset; if the same content already exists returns the existing id.
    pub fn insert_asset(&self, a: &NewAsset, now: i64) -> Result<(i64, bool)> {
        if let Some(id) = self.asset_id_by_hash(&a.hash)? {
            return Ok((id, false));
        }
        // Ids must never be reused after a permanent deletion: thumbnail
        // URLs (cached forever) and working copies are per id.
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

    /// File name of an item using this blob (original or
    /// edit), to show to the user; the start of the hash if nobody uses it.
    pub fn name_for_hash(&self, hash: &str) -> Result<String> {
        // By characters: an invalid hash (damaged catalog) may not
        // be ASCII.
        let name: Option<String> = self
            .conn
            .prepare_cached("SELECT filename FROM assets WHERE hash=?1 OR edited_hash=?1 ORDER BY is_component LIMIT 1")?
            .query_row([hash], |r| r.get(0))
            .optional()?;
        Ok(name.unwrap_or_else(|| hash.chars().take(12).collect()))
    }

    /// Names of the albums (not folders) containing the item.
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

    /// Duration of a video, if known.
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

    /// Live clip linked to an item, if any.
    pub fn live_video_id(&self, id: i64) -> Result<Option<i64>> {
        Ok(self
            .conn
            .prepare_cached("SELECT live_video_id FROM assets WHERE id=?1")?
            .query_row([id], |r| r.get::<_, Option<i64>>(0))
            .optional()?
            .flatten())
    }

    /// Capture date recorded in the catalog.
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

    /// Items chosen by id (e.g. a group on the map), most recent first.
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

    /// All blobs with their codec (for the integrity check). Only
    /// valid hashes (see [`is_valid_hash`]): the others are reported in the
    /// log and never become paths.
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

    /// True if the item from that source was permanently deleted.
    pub fn is_tombstoned(&self, source: &str, source_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM tombstones WHERE source=?1 AND source_id=?2")?
            .exists(params![source, source_id])?)
    }

    /// Items in the trash (all, or only those deleted before `before`).
    pub fn trashed_ids(&self, before: Option<i64>) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id FROM assets WHERE trashed_at IS NOT NULL AND (?1 IS NULL OR trashed_at < ?1)",
        )?;
        let rows = stmt
            .query_map([before], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Permanently deletes from the catalog the given items **that are
    /// in the trash** (the others are ignored), with their parts (Live
    /// video, imported edited version). Returns the deleted ids, the
    /// blobs left without references (with their on-disk size) and the deleted
    /// faces: the files must then be deleted by the caller.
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
            // Linked parts: edited renders, then the Live clips of everything
            // (including that of a render, the edited Live video).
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
            // Blobs no longer used by any item (neither as original nor as edit).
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

    /// Free search. Every word must match (AND): a year ("2023"),
    /// a month ("agosto"), a kind ("video", "raw", "screenshot", "preferiti"),
    /// or text searched at the start of the words of file name, title,
    /// caption, camera/lens and album name.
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
            // FTS prefix (the word in quotes: no FTS syntax from the user).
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
                        // Edited version in Apple Photos set aside: for
                        // the whole rest of the app the original is shown.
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

    /// Runs `f` atomically: all or nothing. Uses a SAVEPOINT, so it
    /// works inside another transaction too, and on error rolls back
    /// without leaving the shared connection halfway through a transaction.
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
                    log::warn!("transaction rollback failed: {rb} (after: {e:#})");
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

    /// Saved adjustments, their version and whether the item is in the trash;
    /// `None` if the item doesn't exist.
    pub fn adjustments_state(&self, id: i64) -> Result<Option<AdjState>> {
        Ok(self
            .conn
            .query_row(
                "SELECT adjustments, adj_ver, trashed_at IS NOT NULL FROM assets WHERE id=?1",
                [id],
                |r| {
                    Ok(AdjState {
                        json: r.get(0)?,
                        ver: r.get(1)?,
                        trashed: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Saves the adjustments only if nobody changed them in the meantime
    /// (same version `ver`) and the item is not in the Trash; false otherwise.
    pub fn set_adjustments_if(&self, id: i64, json: &str, ver: i64) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE assets SET adjustments=?2, adj_ver=adj_ver+1 \
             WHERE id=?1 AND adj_ver=?3 AND trashed_at IS NULL",
            params![id, json, ver],
        )?;
        Ok(n == 1)
    }

    pub fn set_location(&self, ids: &[i64], lat: Option<f64>, lon: Option<f64>) -> Result<()> {
        // Both coordinates or neither, and only real values on Earth:
        // half a position or a NaN must not end up in the catalog.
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

    /// Title and caption (empty = none).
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

    /// Moves the capture date: to an exact value (one item) or by
    /// `shift` seconds (several items, e.g. a camera with the wrong time).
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

    /// Saves shooting data read from the file after the fact.
    pub fn set_shot_info(&self, id: i64, s: &ShotInfo) -> Result<()> {
        self.conn.execute(
            "UPDATE assets SET iso=?2, exposure=?3, fnumber=?4, focal=?5, exif_read=1 WHERE id=?1",
            params![id, s.iso, s.exposure, s.fnumber, s.focal],
        )?;
        Ok(())
    }

    // ---- Albums ----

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
        // Deletes only the album: the photos stay in the library. The contents
        // of a folder move up one level instead of disappearing with it.
        self.atomic(|| {
            self.conn.execute(
                "UPDATE albums SET parent_id=(SELECT parent_id FROM albums WHERE id=?1) WHERE parent_id=?1",
                [id],
            )?;
            self.conn.execute("DELETE FROM albums WHERE id=?1", [id])?;
            Ok(())
        })
    }

    /// Moves an album or a folder into a folder (`None` = top level).
    pub fn move_album(&self, id: i64, parent: Option<i64>) -> Result<()> {
        if let Some(p) = parent {
            // The destination must be a folder and not be inside the album itself.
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

    /// Custom order: moves the items (in the given order) before
    /// `before`, or to the end if `None`. Switches the album to custom order.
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
            // If the album was sorted by date, start from the order the user sees.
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

    /// Shows the original instead of the version edited in Apple Photos (or vice versa).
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

    // ---- Faces and people ----

    /// Next items to analyze for faces (photos, not videos or screenshots).
    /// One version at a time (usually there is only 0): with equality
    /// the `assets_faces_todo` index already gives the order, without sorting everything.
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

    /// Analysis progress: (analyzed, total).
    pub fn faces_progress(&self, version: i64) -> Result<(i64, i64)> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(faces_ver >= ?1), 0), COUNT(*) FROM assets
             WHERE kind != 'video' AND is_component = 0 AND trashed_at IS NULL AND screenshot = 0",
            [version],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// Marks a photo as analyzed with no faces (e.g. unreadable file).
    pub fn mark_faces_done(&self, asset: i64, version: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE assets SET faces_ver=?2 WHERE id=?1",
            params![asset, version],
        )?;
        Ok(())
    }

    /// Saves the faces found in a photo (replacing the automatic ones of
    /// a previous analysis). Returns the ids of the new faces and those
    /// deleted with their vector (cached crops must be deleted,
    /// the in-memory clustering updated).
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

    /// Faces still without a person (and not removed by hand), with their vector:
    /// the only ones to cluster.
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

    /// Everything needed to rebuild the face clustering, read
    /// in a single transaction (one consistent snapshot of the catalog):
    /// sums per person (see [`person_sums`](Self::person_sums)), pending
    /// faces (see [`unassigned_faces`](Self::unassigned_faces)) and the ids
    /// of all faces counted in either. A deleted face
    /// that is not among these ids must not be removed from the rebuilt clustering:
    /// the snapshot already excludes it.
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

    /// Sum of the face vectors of each person (the center, to be
    /// normalized): read as a stream, without keeping the vectors in memory.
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

    /// Applies a clustering: `assign` = (face, person); `new_groups` =
    /// groups of faces that become new unnamed people. Returns
    /// the ids of the new people, in the order of the groups. Assignments to
    /// a person that meanwhile no longer exists (merged into another) and to
    /// faces already sorted out by the user are ignored.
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

    /// "Not this person" for several photos at once: the faces of `person` in
    /// those photos stay without a person and clustering doesn't reassign them.
    /// Returns how many faces were detached.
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

    /// Number of user changes to people and faces (see `person_edits`).
    pub fn person_edits(&self) -> u64 {
        self.person_edits.get()
    }

    /// Deletes unnamed people left without faces.
    fn drop_empty_persons(&self) -> Result<()> {
        self.conn.execute(
            "DELETE FROM persons WHERE name IS NULL AND id NOT IN (SELECT person_id FROM faces WHERE person_id IS NOT NULL)",
            [],
        )?;
        Ok(())
    }

    /// People to show: first those with a name, then the others by number
    /// of photos (only if they appear in at least `min_unnamed` photos).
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

    /// Gives a name to a person. If another person already has that name, the two
    /// are merged: returns the id of the one that remains.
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

    /// Moves all faces of `from` into `into` and deletes `from`.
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

    /// Hides (or shows again) a person in the list.
    pub fn set_person_hidden(&self, id: i64, hidden: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE persons SET hidden=?2 WHERE id=?1",
            params![id, hidden],
        )?;
        Ok(())
    }

    /// Assigns a face to a person. `None` = "not this person": the
    /// face stays without a person and automatic clustering doesn't reassign it.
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

    /// Person with that name (created if it doesn't exist).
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

    /// Faces of a photo, with the person's name if known.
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

    /// Photo and box of a face (to crop its image).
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

    /// True if the catalog has no items yet.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(!self
            .conn
            .prepare_cached("SELECT 1 FROM assets LIMIT 1")?
            .exists([])?)
    }

    /// Everything a library export includes: items not in the
    /// trash (hidden ones too), without the linked parts (they go out with the photo).
    pub fn library_ids(&self) -> Result<Vec<i64>> {
        let mut st = self.conn.prepare("SELECT id FROM assets WHERE trashed_at IS NULL AND is_component = 0 ORDER BY taken_at, id")?;
        let v = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Items that have thumbnails and previews (all except the linked parts).
    pub fn display_ids(&self) -> Result<Vec<i64>> {
        let mut st = self.conn.prepare(
            "SELECT id FROM assets WHERE is_component = 0 ORDER BY taken_at DESC, id DESC",
        )?;
        let v = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Updates the statistics used by the SQLite query planner (after imports,
    /// face analysis, on close): cheap, and keeps the indexes effective.
    pub fn optimize(&self) {
        if let Err(e) = self.conn.execute_batch("PRAGMA optimize;") {
            log::warn!("PRAGMA optimize: {e}");
        }
    }

    /// Rows written by this connection since it was opened.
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
        // Each count reads only a "covering" index (grid, RAW, map),
        // never the full rows: instant even with hundreds of thousands of photos.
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

/// Month from a name in one of the UI languages, whichever is
/// active ("agosto", "August", "août"/"aout", "серпень"/"серпня", "августа"…).
/// 3-letter abbreviations ("ago", "aug") apply only to Italian and
/// English: in other languages they would clash with common words (Portuguese "out").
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
    // Without accents (compared with the word stripped of accents).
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
        // Ukrainian and Russian: nominative and genitive («12 серпня», «12 августа»).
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
    // Full name or 3-letter abbreviation ("ago", "dic").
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

/// Accented Latin letters reduced to the base ("août" → "aout", "märz" → "marz").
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

/// Keeps only rows with a valid hash; the others end up in the log.
fn valid_only<T>(rows: Vec<T>, table: &str, hash: impl Fn(&T) -> &String) -> Vec<T> {
    let before = rows.len();
    let v: Vec<T> = rows
        .into_iter()
        .filter(|r| is_valid_hash(hash(r)))
        .collect();
    if v.len() < before {
        log::warn!(
            "{table}: {} rows with an invalid hash ignored",
            before - v.len()
        );
    }
    v
}

/// Folder of the catalog backups, next to `library.db`.
/// Full integrity check of a catalog on disk (opened read-only,
/// without touching it). Error if SQLite finds problems.
pub fn check_integrity(path: &Path, quick: bool) -> Result<()> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // `quick_check` skips the comparison between tables and indexes: much
    // faster on large catalogs, enough for a freshly made copy.
    let pragma = if quick {
        "PRAGMA quick_check(1)"
    } else {
        "PRAGMA integrity_check(1)"
    };
    let res: String = conn.query_row(pragma, [], |r| r.get(0))?;
    anyhow::ensure!(res == "ok", "{}: {res}", tr!(CatalogDamaged));
    Ok(())
}

pub fn backup_dir(db_path: &Path) -> std::path::PathBuf {
    db_path.parent().unwrap_or(Path::new(".")).join("backups")
}

/// Safety backups kept for each kind (before an import, before a
/// restore, damaged catalog, before migrations): the 2 most
/// recent, older ones are deleted. For periodic ones
/// [`AUTO_BACKUPS_KEPT`] applies; manual ones are never deleted automatically.
pub const BACKUPS_KEPT_PER_LABEL: usize = 2;

/// Label of the periodic backups made on open (part of the file name on
/// disk). Up to 0.1.9 the labels were Italian: `backup_family` still reads
/// those names, so old backups keep their retention.
pub const AUTO_BACKUP_LABEL: &str = "auto";

/// Label of the backups made before a catalog migration, followed by the
/// new schema version (`before-v6`).
pub const BEFORE_MIGRATION_PREFIX: &str = "before-v";

/// Periodic backups kept (at most one every 24 hours, only if the catalog
/// changed and another backup isn't already running).
pub const AUTO_BACKUPS_KEPT: usize = 3;

/// How many backups to keep for a kind.
fn kept_for(family: &str) -> usize {
    if family == AUTO_BACKUP_LABEL {
        AUTO_BACKUPS_KEPT
    } else {
        BACKUPS_KEPT_PER_LABEL
    }
}

/// Family of a backup made by the app, from the file name
/// (`library-YYYYMMDD-HHMMSS-<label>.db`): backups of the same family
/// are counted together for cleanup (see `kept_for`). `None` for those
/// never to touch (manual or unknown). Backups before migrations
/// (`before-vN`) are a single family, whatever the version.
/// The Italian labels written up to 0.1.9 count in the same family as
/// their English names (`giornaliero` is the even older name of the
/// periodic ones), so the old backups go away as new ones are made.
fn backup_family(name: &str) -> Option<&'static str> {
    let label = name
        .strip_prefix("library-")?
        .strip_suffix(".db")?
        .get(16..)?;
    match label {
        "before-import" | "prima-dell-import" => Some("before-import"),
        "before-restore" | "prima-del-ripristino" => Some("before-restore"),
        "damaged" | "danneggiato" => Some("damaged"),
        "auto" | "automatico" | "giornaliero" => Some(AUTO_BACKUP_LABEL),
        l if l.starts_with(BEFORE_MIGRATION_PREFIX) || l.starts_with("prima-della-v") => {
            Some(BEFORE_MIGRATION_PREFIX)
        }
        _ => None,
    }
}

/// Is this file name a periodic backup (also with the labels written up
/// to 0.1.9)?
pub fn is_auto_backup(name: &str) -> bool {
    backup_family(name) == Some(AUTO_BACKUP_LABEL)
}

/// Suffix of the copies of the catalog (and of WAL and index) set aside
/// at the start of a restore, in the backups folder.
pub const RESTORE_ASIDE_SUFFIX: &str = ".restore-aside.tmp";

/// The same suffix as written up to 0.1.9: such leftovers are still
/// recognized and cleaned up.
pub const LEGACY_RESTORE_ASIDE_SUFFIX: &str = ".ripristino.tmp";

/// Copy set aside by a restore, with the current or the old suffix.
pub fn is_restore_aside(name: &str) -> bool {
    name.ends_with(RESTORE_ASIDE_SUFFIX) || name.ends_with(LEGACY_RESTORE_ASIDE_SUFFIX)
}

/// After how long a temporary file in the backups folder (backup being
/// written, copy set aside by a restore) is a leftover to remove.
const BACKUP_TEMP_STALE: std::time::Duration = std::time::Duration::from_secs(600);

/// Backup folders with a restore in progress in this process: their
/// set-aside copies (`RESTORE_ASIDE_SUFFIX`) are not touched, whatever
/// the file date (the copy may have the catalog's one).
static RESTORES_IN_PROGRESS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

fn restore_key(dir: &Path) -> std::path::PathBuf {
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
}

/// A restore starts putting copies aside in `dir`: until
/// `restore_aside_end` the cleanup doesn't touch them.
pub(crate) fn restore_aside_begin(dir: &Path) {
    let key = restore_key(dir);
    RESTORES_IN_PROGRESS.lock_ok().push(key);
}

/// See `restore_aside_begin` (a single entry per call).
pub(crate) fn restore_aside_end(dir: &Path) {
    let key = restore_key(dir);
    let mut g = RESTORES_IN_PROGRESS.lock_ok();
    if let Some(i) = g.iter().position(|k| *k == key) {
        g.remove(i);
    }
}

pub(crate) fn restore_in_progress(dir: &Path) -> bool {
    let key = restore_key(dir);
    RESTORES_IN_PROGRESS.lock_ok().contains(&key)
}

/// Backups being restored in this process (full path): the
/// cleanup doesn't delete them until the restore is finished, even if
/// meanwhile a new backup of the same family makes them the oldest.
static PROTECTED_BACKUPS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// Protects a backup from cleanup while it lives (see `PROTECTED_BACKUPS`).
pub(crate) struct ProtectedBackup(std::path::PathBuf);

impl ProtectedBackup {
    pub(crate) fn new(path: &Path) -> Self {
        let key = restore_key(path);
        PROTECTED_BACKUPS.lock_ok().push(key.clone());
        Self(key)
    }
}

impl Drop for ProtectedBackup {
    fn drop(&mut self) {
        let mut g = PROTECTED_BACKUPS.lock_ok();
        if let Some(i) = g.iter().position(|k| *k == self.0) {
            g.remove(i);
        }
    }
}

fn is_protected_backup(path: &Path) -> bool {
    let key = restore_key(path);
    PROTECTED_BACKUPS.lock_ok().contains(&key)
}

/// Deletes automatic backups beyond the most recent ones for each kind, each
/// with its WAL and its index (`-wal`, `-shm`, present in the raw
/// copies of a damaged catalog), plus the temporary files left by interrupted
/// backups or restores (older than 10 minutes).
pub fn prune_backups(dir: &Path) {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect();
    // The name starts with date and time: in reverse order, most recent first.
    names.sort_by(|a, b| b.cmp(a));
    let remove = |n: &str| {
        if let Err(e) = crate::fsx::remove_file_if_exists(&dir.join(n)) {
            log::warn!("{n}: old backup not deleted: {e}");
        }
    };
    let mut seen: std::collections::HashMap<&'static str, usize> = std::collections::HashMap::new();
    let restoring = restore_in_progress(dir);
    for n in &names {
        let aside = is_restore_aside(n);
        let temp = (n.starts_with(".library-") && n.ends_with(".tmp")) || aside;
        if temp {
            // Copies set aside by a restore still in progress: they are needed.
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
            // A backup being restored stays (it is removed at the
            // next cleanup).
            if is_protected_backup(&dir.join(n)) {
                continue;
            }
            // WAL and index before the catalog: never left without their file.
            remove(&format!("{n}-wal"));
            remove(&format!("{n}-shm"));
            remove(n);
        }
    }
}

/// Format version read from the catalog: an integer from 1 up (even
/// written as text); `None` for any other value.
fn schema_number(v: &rusqlite::types::Value) -> Option<i64> {
    use rusqlite::types::Value;
    let n = match v {
        Value::Integer(n) => *n,
        Value::Text(t) => t.trim().parse().ok()?,
        _ => return None,
    };
    (n >= 1).then_some(n)
}

/// SQLite temporary data on file (`PRAGMA temp_store = FILE`) while
/// it lives: on drop it goes back to memory.
struct TempOnDisk<'a>(&'a Connection);

impl Drop for TempOnDisk<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.0.execute_batch("PRAGMA temp_store = MEMORY;") {
            log::warn!("temp_store not set back to memory: {e}");
        }
    }
}

/// Free space required for a backup, in multiples of the catalog
/// size: the copy itself plus headroom for the WAL and for the
/// app's work (a disk filled by the backup would block everything else).
const BACKUP_SPACE_FACTOR: u64 = 3;

/// Kind of backup, for the free space it requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackupKind {
    /// Ordinary backup: [`BACKUP_SPACE_FACTOR`] times the catalog.
    Normal,
    /// Backup before a schema migration: without it, the library doesn't
    /// open, so the copy plus a fifth of headroom is enough (see
    /// [`backup_space_needed`]).
    Migration,
}

/// First local timestamp (`YYYYMMDD-HHMMSS`), from now on, for which
/// `is_taken` is false: on a clash it moves to the next second, so names built
/// from it never overwrite each other and stay in time order.
pub(crate) fn free_stamp(is_taken: impl Fn(&str) -> bool) -> String {
    let mut when = chrono::Local::now();
    loop {
        let stamp = when.format("%Y%m%d-%H%M%S").to_string();
        if !is_taken(&stamp) {
            return stamp;
        }
        when += chrono::Duration::seconds(1);
    }
}

/// Free space required for the backup of a catalog of `size` bytes.
fn backup_space_needed(size: u64, kind: BackupKind) -> u64 {
    match kind {
        BackupKind::Normal => size.saturating_mul(BACKUP_SPACE_FACTOR),
        BackupKind::Migration => size.saturating_add(size / 5),
    }
}

/// Error of kind `NoSpace` if `free` (unknown: we try) is not enough
/// for a backup that requires `needed` bytes.
fn check_backup_space(needed: u64, free: Option<u64>, kind: BackupKind) -> Result<()> {
    let Some(free) = free.filter(|&f| f < needed) else {
        return Ok(());
    };
    let (needed, free) = (crate::i18n::fmt_bytes(needed), crate::i18n::fmt_bytes(free));
    // With the kind: before an import the UI offers "Import
    // anyway" (without backup); before a migration it explains that the
    // library opens only by freeing up space.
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
    // Free name: two backups in the same second (e.g. an automatic one and
    // a manual one with the same label) don't overwrite each other; move to the
    // next second, so the names stay in time order.
    let names = |stamp: &str| {
        (
            dir.join(format!("library-{stamp}-{label}.db")),
            dir.join(format!(".library-{stamp}-{label}.tmp")),
        )
    };
    let stamp = free_stamp(|stamp| {
        let (dest, tmp) = names(stamp);
        dest.exists() || tmp.exists()
    });
    let (dest, tmp) = names(&stamp);
    // A half-written copy (disk full, error) doesn't stay.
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
    // The rename must reach the disk like the contents.
    crate::store::sync_dir(dir);
    prune_backups(dir);
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_stamp_skips_taken_seconds_in_order() {
        let first = free_stamp(|_| false);
        let taken = std::cell::RefCell::new(Vec::new());
        // The first three candidates are taken: the fourth comes back,
        // later than all of them.
        let got = free_stamp(|s| {
            let mut t = taken.borrow_mut();
            t.push(s.to_string());
            t.len() <= 3
        });
        let t = taken.into_inner();
        assert_eq!(t.len(), 4);
        assert!(t.windows(2).all(|w| w[0] < w[1]), "{t:?}");
        assert_eq!(got, t[3]);
        assert!(got.as_str() > first.as_str());
        assert_eq!(got.len(), "YYYYMMDD-HHMMSS".len());
    }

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

        // Outside the trash nothing is deleted.
        let p = db.purge(&[id]).unwrap();
        assert_eq!((p.ids.len(), p.freed.len()), (0, 0));
        assert!(db.asset(id).unwrap().is_some());
        db.trash(&[id], Some(1)).unwrap();

        let p = db.purge(&[id]).unwrap();
        assert_eq!(p.ids, [id]);
        let mut hs: Vec<_> = p.freed.iter().map(|(h, _)| h.as_str()).collect();
        hs.sort();
        assert_eq!(hs, ["orig", "render"], "original and edit freed");
        assert!(
            db.asset(rid).unwrap().is_none(),
            "the edited render goes away with the photo"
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

    /// Catalog as v0.1.3 leaves it (schema v3): `n` items imported
    /// from a folder, each with a face (f32 vectors), some remembered
    /// deletions and the grid index in its form at the time.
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
            let src = format!("/Users/someone/Pictures/Holiday 2023/SD Card/DCIM/100CANON/IMG_{i:05}.JPG|4123456|1692000000123456789");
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
            // v4 catalog as v0.1.5 leaves it.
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
        // Previous data and search remain.
        assert_eq!(db.grid(Filter::All).unwrap().len(), 20);
        let ids = |q: &str| -> Vec<i64> { db.search(q).unwrap().iter().map(|g| g.0).collect() };
        assert_eq!(ids("tramonto"), vec![3]);
        let rating: i64 = db
            .conn
            .query_row("SELECT rating FROM assets WHERE id=3", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rating, 0);
        // Keywords enter the search and follow it through changes.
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
        // Ancestors enter the search: "montagna" also finds the photo
        // linked only to "Dolomiti".
        let mut m = ids("montagna");
        m.sort();
        assert_eq!(m, vec![5, 6]);
        // Moving a keyword updates the photos of the descendants.
        db.conn
            .execute("UPDATE keywords SET parent_id=3 WHERE id=2", [])
            .unwrap();
        assert_eq!(ids("mare"), vec![5]);
        assert_eq!(ids("montagna"), vec![6]);
        db.conn
            .execute("UPDATE keywords SET parent_id=1 WHERE id=2", [])
            .unwrap();
        // No cycles, no "|" in the name, no duplicates even non-ASCII.
        assert!(db
            .conn
            .execute("UPDATE keywords SET parent_id=2 WHERE id=1", [])
            .is_err());
        assert!(db
            .conn
            .execute(
                "INSERT INTO keywords(name, name_key, created_at) VALUES ('a|b', 'a|b', 0)",
                []
            )
            .is_err());
        assert!(db
            .conn
            .execute(
                "INSERT INTO keywords(name, name_key, created_at) VALUES ('MARE', 'mare', 0)",
                []
            )
            .is_err());
        assert!(db
            .conn
            .execute("UPDATE assets SET rating=6 WHERE id=1", [])
            .is_err());
        // At most 8 levels: a chain 100..107, then a branch of 3
        // levels (200..202) that can only be moved where it fits.
        for i in 0..8 {
            let parent = if i == 0 {
                "NULL".to_string()
            } else {
                (99 + i).to_string()
            };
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
        // Deleting the parent keyword also removes the children and the
        // links, and the search no longer finds them.
        db.conn
            .execute("DELETE FROM keywords WHERE id=1", [])
            .unwrap();
        assert!(ids("alpi").is_empty());
        let links: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM asset_keywords", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 0);
        // Ignored duplicate pairs: always with a < b.
        assert!(db
            .conn
            .execute("INSERT INTO dup_ignored VALUES (4, 2)", [])
            .is_err());
        // Library identifier: created once and then stable.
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
        // Backup of v3 before the migration.
        let backups: Vec<String> = std::fs::read_dir(backup_dir(&path))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            backups
                .iter()
                .any(|b| b.ends_with(&format!("-before-v{SCHEMA_VERSION}.db"))),
            "{backups:?}"
        );
        // Face vectors: half the bytes, same values (within f16 error).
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
        // Sources and remembered deletions intact, tombstones without rowid.
        assert_eq!(db.source_asset("folder", "/Users/someone/Pictures/Holiday 2023/SD Card/DCIM/100CANON/IMG_00042.JPG|4123456|1692000000123456789").unwrap(), Some(42));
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
        // The grid index was rebuilt in the covering form.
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
        // Reopening redoes nothing.
        drop(db);
        Db::open(&path).unwrap();
    }

    /// Measurement (cargo test -- --ignored --nocapture catalog_size): size
    /// of a synthetic v3 catalog before and after migration and compaction,
    /// and the sources table with and without rowid.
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
        eprintln!("synthetic catalog ({n} items, {n} sources, {n} faces): v3 {v3:.2} MB, migrated {migrated:.2} MB ({free}/{pages} free pages, automatic compaction: {auto}), compacted {vacuumed:.2} MB");
        // Sources: with rowid (as it is) and without, with the per-item index.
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
                    "with rowid"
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
            "small catalog: nothing to do"
        );
        db.conn.execute_batch("CREATE TABLE filler(x BLOB); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 2000) INSERT INTO filler SELECT randomblob(2000) FROM n; PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        assert!(!db.vacuum_if_fragmented().unwrap(), "no free pages");
        db.conn
            .execute_batch("DELETE FROM filler; PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let before = std::fs::metadata(&path).unwrap().len();
        assert!(db.vacuum_if_fragmented().unwrap());
        assert!(std::fs::metadata(&path).unwrap().len() < before / 4);
    }

    /// Italian labels written up to 0.1.9: same families and retention.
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
            "other-file.db",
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
                "library-20240101-000000-manuale.db",
                "library-20240102-000000-manuale.db",
                "library-20240102-000000-prima-dell-import.db",
                // The old daily ones count with the automatic ones (3).
                "library-20240103-000000-giornaliero.db",
                "library-20240103-000000-manuale.db",
                "library-20240103-000000-prima-dell-import.db",
                "library-20240104-000000-automatico.db",
                "library-20240104-000000-manuale.db",
                "library-20240105-000000-automatico.db",
                "library-20240201-000000-prima-della-v3.db",
                "library-20240301-000000-prima-della-v4.db",
                "other-file.db",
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
        // Temporary files: old ones (interrupted operations) are removed,
        // recent ones (maybe in progress) stay.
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
        // Written as a number or as text: valid.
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
        // A kind written by a future version: no constraint rejects it.
        db.conn
            .execute(
                "INSERT INTO damaged(hash, kind, found_at) VALUES (?1, 'future', 1)",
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
        // An entry without its original in the catalog is not listed.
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
            "never below the one from before a restore"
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
            "already known and not rewritten: stays as it is"
        );
        db.insert_blob("h", Codec::Zstd, 10, 4, true).unwrap();
        assert_eq!(
            db.blob_codec("h").unwrap(),
            Some(Codec::Zstd),
            "rewritten: the new codec applies"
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
            "a new import retries it"
        );
        db.insert_blob("n", Codec::Raw, 1, 1, true).unwrap();
        assert!(
            db.insert_asset(&mk("n"), 0).unwrap().0 > v,
            "ids not reused"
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
            "was no longer in the trash"
        );
        assert!(db.trashed_ids(None).unwrap().is_empty());
        // Render imported only as an edit: becomes part of the photo.
        let (b, _) = db.insert_asset(&mk("b"), 0).unwrap();
        db.map_source("applephotos", "U1#edit", b).unwrap();
        assert!(db.mark_render_component(b).unwrap());
        // Same file already imported from a folder: stays an item of its own.
        let (c, _) = db.insert_asset(&mk("c"), 0).unwrap();
        db.map_source("folder", "/photos/c.jpg", c).unwrap();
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
        assert_eq!(backups.len(), 1, "one backup before the migration");
        assert!(backups[0]
            .file_name()
            .to_string_lossy()
            .contains(&format!("before-v{SCHEMA_VERSION}")));
        // The backup is the v1 catalog, openable.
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
        // Screenshot recognized from the PNG without a camera.
        assert_eq!(
            db.grid(Filter::Screenshots)
                .unwrap()
                .iter()
                .map(|g| g.0)
                .collect::<Vec<_>>(),
            [2]
        );
        // Search on existing data.
        let ids = |q: &str| {
            db.search(q)
                .unwrap()
                .iter()
                .map(|g| g.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("positano"), [1]);
        assert_eq!(ids("canon"), [1]);
        assert_eq!(ids("costiera"), [1], "album name");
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
            assert_eq!(ids(m), [1], "month «{m}»");
        }
        assert_eq!(ids("août 2022"), Vec::<i64>::new());
        assert_eq!(ids("screenshot"), [2]);
        assert_eq!(ids("Screenshots"), [2]);
        assert_eq!(
            ids("\"*) OR"),
            Vec::<i64>::new(),
            "the user's FTS syntax doesn't break the query"
        );
        // Reopening redoes neither the migration nor other backups.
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
            "the trash doesn't show up in search"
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
            "a folder doesn't go inside itself"
        );
        assert!(
            db.move_album(sub, Some(al)).is_err(),
            "only inside a folder"
        );
        db.move_album(al, Some(folder)).unwrap();
        // Deleting a folder moves its contents up one level.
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
        assert_eq!(cover(&db), Some(b), "the most recent by default");
        db.set_album_cover(al, Some(a)).unwrap();
        assert_eq!(cover(&db), Some(a));
        db.trash(&[a], Some(1)).unwrap();
        assert_eq!(
            cover(&db),
            Some(b),
            "cover in the trash: back to the most recent"
        );

        // Sorting: by date and custom.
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
        // Catalog from a future version with different tables: the base
        // schema must not even try to create itself (it would fail with an
        // incomprehensible error, or modify it).
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO meta VALUES ('schema_version', '99');
             CREATE TABLE assets(altro TEXT);",
        )
        .unwrap();
        drop(c);
        let err = Db::open(&path).err().expect("refused").to_string();
        assert_eq!(err, tr!(LibraryTooNew));
        let c = Connection::open(&path).unwrap();
        let blobs: bool = c
            .prepare("SELECT 1 FROM sqlite_master WHERE name='blobs'")
            .unwrap()
            .exists([])
            .unwrap();
        assert!(!blobs, "catalog not touched");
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
        for h in ["photo", "clip", "render", "other"] {
            db.insert_blob_test(h, "raw", 1, 1).unwrap();
        }
        let (photo, _) = db.insert_asset(&mk("photo", "image"), 0).unwrap();
        let (clip, _) = db.insert_asset(&mk("clip", "video"), 0).unwrap();
        let (render, _) = db.insert_asset(&mk("render", "image"), 0).unwrap();
        let (other, _) = db.insert_asset(&mk("other", "image"), 0).unwrap();
        db.link_live(photo, clip).unwrap();
        db.set_edited(photo, "render", "jpg").unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [render])
            .unwrap();
        db.forget_failed_import("photo", 0).unwrap();
        for id in [photo, clip, render] {
            assert!(
                db.asset(id).unwrap().is_none(),
                "{id} stays invisible in the catalog"
            );
        }
        for h in ["photo", "clip", "render"] {
            assert!(db.blob_codec(h).unwrap().is_none(), "{h}");
        }
        assert!(db.asset(other).unwrap().is_some());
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
        // Imported earlier: the photo `b` with its Live video `d`.
        let (old_photo, _) = db.insert_asset(&mk(&h('b'), "image"), 100).unwrap();
        let (old_clip, _) = db.insert_asset(&mk(&h('d'), "video"), 100).unwrap();
        db.link_live(old_photo, old_clip).unwrap();
        // New: `a`, whose edit matches `b` (already in the catalog), and
        // its Live video `c`. The same import instant doesn't matter: what matters is
        // the id read at the start of the import.
        let start = db.last_asset_id().unwrap();
        let (photo, _) = db.insert_asset(&mk(&h('a'), "image"), 100).unwrap();
        let (clip, _) = db.insert_asset(&mk(&h('c'), "video"), 100).unwrap();
        db.link_live(photo, clip).unwrap();
        db.set_edited(photo, &h('b'), "jpg").unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [old_photo])
            .unwrap();
        db.record_verify(&[(h('a'), Damage::Corrupt)], &[], 0)
            .unwrap();
        db.forget_failed_import(&h('a'), start).unwrap();
        // New parts removed, and the damage mark of the removed photo.
        for id in [photo, clip] {
            assert!(db.asset(id).unwrap().is_none());
        }
        assert!(
            db.blob_codec(&h('a')).unwrap().is_none() && db.blob_codec(&h('c')).unwrap().is_none()
        );
        assert!(db.damaged_hashes().unwrap().is_empty());
        // The pre-existing photo stays, visible again, with its Live.
        let v = db
            .asset(old_photo)
            .unwrap()
            .expect("already imported: stays");
        assert_eq!(v.live_video_id, Some(old_clip));
        let visible: i64 = db
            .conn
            .query_row(
                "SELECT is_component FROM assets WHERE id=?1",
                [old_photo],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(visible, 0);
        assert!(
            db.blob_codec(&h('b')).unwrap().is_some() && db.blob_codec(&h('d')).unwrap().is_some()
        );
    }

    /// A pre-existing part also used as an edit by another
    /// item stays a part (invisible in the grid); the faces of the
    /// new parts go away with them.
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
        for x in ["other", "render", "new", "clip"] {
            db.insert_blob_test(x, "raw", 1, 1).unwrap();
        }
        let (other, _) = db.insert_asset(&mk("other"), 0).unwrap();
        let (render, _) = db.insert_asset(&mk("render"), 0).unwrap();
        db.set_edited(other, "render", "jpg").unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [render])
            .unwrap();
        let start = db.last_asset_id().unwrap();
        let (new_photo, _) = db.insert_asset(&mk("new"), 0).unwrap();
        let (clip, _) = db.insert_asset(&mk("clip"), 0).unwrap();
        db.set_edited(new_photo, "render", "jpg").unwrap();
        db.link_live(new_photo, clip).unwrap();
        db.conn
            .execute_batch(&format!(
                "INSERT INTO faces(asset_id, x, y, w, h, score, embedding) VALUES ({clip}, 0, 0, 1, 1, 1, x'0000');"
            ))
            .unwrap();
        let faces = db.forget_failed_import("new", start).unwrap();
        assert_eq!(faces.len(), 1, "the face of the new clip");
        assert!(db.asset(clip).unwrap().is_none());
        let comp: i64 = db
            .conn
            .query_row(
                "SELECT is_component FROM assets WHERE id=?1",
                [render],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(comp, 1, "still the edit of another item");
        assert!(db.asset(other).unwrap().is_some());
    }

    /// A pre-existing part used only by a new part (the Live video
    /// of a new render) becomes visible again when that one is removed, even if
    /// it comes first in the list of parts.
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
        for x in ["clip", "new", "render"] {
            db.insert_blob_test(x, "raw", 1, 1).unwrap();
        }
        // Already present, with the lowest id: the video `clip`, hidden.
        let (clip, _) = db.insert_asset(&mk("clip", "video"), 0).unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [clip])
            .unwrap();
        let start = db.last_asset_id().unwrap();
        // New: the photo and its render, which has `clip` as Live video.
        let (new_photo, _) = db.insert_asset(&mk("new", "image"), 0).unwrap();
        let (render, _) = db.insert_asset(&mk("render", "image"), 0).unwrap();
        db.set_edited(new_photo, "render", "jpg").unwrap();
        db.conn
            .execute("UPDATE assets SET is_component=1 WHERE id=?1", [render])
            .unwrap();
        db.link_live(render, clip).unwrap();
        db.forget_failed_import("new", start).unwrap();
        assert!(db.asset(new_photo).unwrap().is_none());
        assert!(db.asset(render).unwrap().is_none());
        let comp: i64 = db
            .conn
            .query_row("SELECT is_component FROM assets WHERE id=?1", [clip], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(comp, 0, "nobody uses it anymore: visible again");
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

    /// Old Italian and new English labels of the same kind are counted
    /// together: the newest ones are kept, whatever the name.
    #[test]
    fn legacy_and_new_labels_share_retention() {
        let dir = tempfile::tempdir().unwrap();
        for n in [
            "library-20260101-120000-automatico.db",
            "library-20260102-120000-giornaliero.db",
            "library-20260103-120000-automatico.db",
            "library-20260104-120000-auto.db",
            "library-20260105-120000-auto.db",
            "library-20260101-120000-prima-dell-import.db",
            "library-20260102-120000-before-import.db",
            "library-20260103-120000-before-import.db",
            "library-20260101-120000-manuale.db",
            "library-20260102-120000-prima-della-v5.db",
            "library-20260103-120000-before-v6.db",
            "library-20260104-120000-before-v7.db",
        ] {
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
                "library-20260101-120000-manuale.db",
                "library-20260102-120000-before-import.db",
                "library-20260103-120000-automatico.db",
                "library-20260103-120000-before-import.db",
                "library-20260103-120000-before-v6.db",
                "library-20260104-120000-auto.db",
                "library-20260104-120000-before-v7.db",
                "library-20260105-120000-auto.db",
            ]
        );
        assert!(is_auto_backup("library-20260101-120000-automatico.db"));
        assert!(is_auto_backup("library-20260101-120000-auto.db"));
        assert!(!is_auto_backup("library-20260101-120000-manual.db"));
        assert!(is_restore_aside("library.db-wal.ripristino.tmp"));
        assert!(is_restore_aside("library.db.restore-aside.tmp"));
    }

    #[test]
    fn only_three_automatic_backups_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        for d in 1..=5 {
            for label in ["auto", "manual"] {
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
        let auto: Vec<_> = left.iter().filter(|n| n.ends_with("-auto.db")).collect();
        assert_eq!(
            auto,
            [
                "library-20260103-120000-auto.db",
                "library-20260104-120000-auto.db",
                "library-20260105-120000-auto.db"
            ]
        );
        assert_eq!(
            left.iter().filter(|n| n.ends_with("-manual.db")).count(),
            5,
            "manual ones are not touched"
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
        // Rewritten by the import: no longer damaged.
        db.insert_blob(&h, Codec::Raw, 4, 4, true).unwrap();
        assert_eq!(db.blob_known(&h).unwrap().unwrap().damaged, None);
        db.record_verify(&[(h.clone(), Damage::Corrupt)], &[], 2)
            .unwrap();
        // Damaged stays damaged even if it later turns out only unreadable.
        db.record_verify(&[(h.clone(), Damage::Unreadable)], &[], 3)
            .unwrap();
        assert_eq!(db.damaged_hashes().unwrap(), [(h.clone(), Damage::Corrupt)]);
        db.record_verify(&[], std::slice::from_ref(&h), 4).unwrap();
        assert!(
            db.damaged_hashes().unwrap().is_empty(),
            "intact at the next verification"
        );
        // Unreadable (disk unplugged): a kind of its own.
        db.record_verify(&[(h.clone(), Damage::Unreadable)], &[], 5)
            .unwrap();
        assert_eq!(
            db.blob_known(&h).unwrap().unwrap().damaged,
            Some(Damage::Unreadable)
        );
        // A blob that left the catalog during verification is not marked.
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
        // Off the boot disk the cache compensates for the lack of mmap, but
        // only for the write connection: readers stay small.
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
        assert!(b > a, "id {b} reused after purging {a}");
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

    /// Execution plan of a query (the "detail" rows of EXPLAIN QUERY PLAN).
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
            assert!(has(i), "index {i} is missing");
        }
        assert!(!has("faces_person"), "replaced by the covering one");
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
                wrong.push(format!("{sql}\n  plan: {p}\n  expected: {want}"));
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
        assert_eq!(rec[14], 1 | 4, "RAW + favorite");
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
            "id beyond u32"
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
        // Detached by hand: they don't come back with clustering, nor are they "pending".
        assert!(db.unassigned_faces().unwrap().is_empty());
        assert_eq!(db.remove_from_person(p, &ids[2..]).unwrap(), 1);
        assert!(
            db.persons(1).unwrap().is_empty(),
            "unnamed person without faces deleted"
        );
        // Re-analysis: the old automatic faces are returned (for the crops).
        let (_, removed) = db.save_faces(ids[0], 2, &[face(0.5)]).unwrap();
        assert!(removed.is_empty(), "faces chosen by hand stay");
        db.conn.execute("UPDATE faces SET manual = 0", []).unwrap();
        let (new, removed) = db.save_faces(ids[0], 2, &[face(0.5)]).unwrap();
        assert_eq!(removed.len(), 2);
        assert_eq!(new.len(), 1);
    }

    /// A failed import whose content matches the edit of a
    /// pre-existing item: only the new item is removed; the link
    /// with the edit and the blob stay.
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
        let (old_photo, _) = db.insert_asset(&mk(&h('a')), 0).unwrap();
        db.set_edited(old_photo, &h('f'), "jpg").unwrap();
        let start = db.last_asset_id().unwrap();
        // The same content as the edit, imported as an item of its own.
        let (new_photo, new) = db.insert_asset(&mk(&h('f')), 0).unwrap();
        assert!(new);
        db.record_verify(&[(h('f'), Damage::Corrupt)], &[], 0)
            .unwrap();
        db.forget_failed_import(&h('f'), start).unwrap();
        assert!(
            db.asset(new_photo).unwrap().is_none(),
            "the new one is removed"
        );
        let v = db.asset(old_photo).unwrap().expect("the old one stays");
        assert_eq!(v.edited_hash.as_deref(), Some(h('f').as_str()));
        assert!(
            db.blob_codec(&h('f')).unwrap().is_some(),
            "blob still registered"
        );
        assert!(db.blob_referenced(&h('f')).unwrap());
        assert_eq!(
            db.damaged_hashes().unwrap(),
            [(h('f'), Damage::Corrupt)],
            "still damaged: the mark stays"
        );
        // With nobody else using it, instead, everything goes away.
        db.forget_failed_import(&h('a'), 0).unwrap();
        assert!(db.asset(old_photo).unwrap().is_none());
        assert!(!db.blob_referenced(&h('a')).unwrap());
    }

    /// The backup before a migration asks for little more than the catalog (the
    /// library must open even on an almost full disk); if even that is
    /// missing, a `NoSpace` error explaining it.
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
