//! Catalogo SQLite: metadati, album (solo riferimenti), mappatura sorgenti.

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
    pub i64,         // id
    pub i64,         // taken_at
    pub u32,         // width
    pub u32,         // height
    pub &'static str, // kind
    pub bool,        // favorite
    pub bool,        // live photo
    pub u32,         // versione delle regolazioni (per invalidare le miniature)
);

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
pub type FaceVec = (i64, Option<i64>, bool, Vec<f32>);

pub struct Db {
    pub conn: Connection,
}

fn kind_static(k: &str) -> &'static str {
    match k {
        "video" => "video",
        "raw" => "raw",
        _ => "image",
    }
}

/// Blob liberato da un purge: (hash, byte occupati sul disco).
pub type FreedBlob = (String, u64);

/// Versione del formato del catalogo che questa build sa gestire.
pub const SCHEMA_VERSION: i64 = 3;

/// Nomi di file tipici degli screenshot (macOS, iOS, Windows, Android, in
/// varie lingue). Confronto senza maiuscole.
pub const SCREENSHOT_PREFIXES: &[&str] = &[
    "screenshot", "screen shot", "schermata", "istantanea schermo", "bildschirmfoto",
    "captura de pantalla", "capture d", "schermafbeelding", "skärmavbild",
];

/// Riconoscimento degli screenshot da nome, formato e assenza di fotocamera.
pub fn looks_like_screenshot(filename: &str, ext: &str, make: Option<&str>, user_comment: Option<&str>) -> bool {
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
];

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::tune(&conn)?;
        let fresh = !conn
            .prepare("SELECT 1 FROM sqlite_master WHERE name='assets'")?
            .exists([])?;
        conn.execute_batch(SCHEMA)?;
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('schema_version', '1')",
            [],
        )?;
        // Un catalogo creato da una versione più nuova di PhotoApp potrebbe
        // avere strutture che questa non conosce: meglio non toccarlo.
        let version: i64 = conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key='schema_version'",
            [],
            |r| r.get(0),
        )?;
        if version > SCHEMA_VERSION {
            anyhow::bail!(
                "questa libreria è stata creata con una versione più recente di PhotoApp: aggiorna l'app per aprirla"
            );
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
            // un catalogo appena creato, che è vuoto).
            if !fresh {
                backup_to(&conn, &backup_dir(path), &format!("prima-della-v{SCHEMA_VERSION}"))?;
            }
            let db = Self { conn };
            db.atomic(|| {
                for (i, sql) in MIGRATIONS.iter().enumerate().skip((version - 1) as usize) {
                    db.conn.execute_batch(sql)?;
                    db.conn.execute(
                        "UPDATE meta SET value=?1 WHERE key='schema_version'",
                        [(i as i64 + 2).to_string()],
                    )?;
                }
                Ok(())
            })?;
            return db.finish_open();
        }
        Self { conn }.finish_open()
    }

    fn finish_open(self) -> Result<Self> {
        // Indice "coprente" per la griglia principale: la query non deve
        // leggere le righe complete (decine di migliaia di accessi casuali).
        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS assets_grid ON assets(taken_at DESC, id DESC, width, height, kind,
               favorite, live_video_id, adj_ver) WHERE trashed_at IS NULL AND hidden=0 AND is_component=0",
        )?;
        Ok(self)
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
        Self::tune(&conn)?;
        Ok(Self { conn })
    }

    fn tune(conn: &Connection) -> Result<()> {
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(
            "PRAGMA temp_store = MEMORY; PRAGMA cache_size = -32768; PRAGMA mmap_size = 268435456;",
        )?;
        Ok(())
    }

    pub fn insert_blob(&self, hash: &str, codec: &str, orig: u64, stored: u64) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO blobs(hash, codec, orig_size, stored_size) VALUES (?1,?2,?3,?4)",
            params![hash, codec, orig as i64, stored as i64],
        )?;
        Ok(())
    }

    pub fn blob_codec(&self, hash: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT codec FROM blobs WHERE hash=?1", [hash], |r| r.get(0))
            .optional()?)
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

    /// Nome del file di un elemento che usa questo blob (originale o modifica).
    pub fn filename_for_hash(&self, hash: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT filename FROM assets WHERE hash=?1 OR edited_hash=?1 ORDER BY is_component LIMIT 1",
                [hash],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Nomi degli album (non cartelle) che contengono l'elemento.
    pub fn albums_of(&self, id: i64) -> Result<Vec<String>> {
        let mut st = self.conn.prepare_cached(
            "SELECT al.name FROM album_assets aa JOIN albums al ON al.id = aa.album_id
             WHERE aa.asset_id = ?1 AND al.is_folder = 0 ORDER BY al.name COLLATE NOCASE",
        )?;
        let v = st.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Durata di un video, se nota.
    pub fn duration_ms(&self, id: i64) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row("SELECT duration_ms FROM assets WHERE id=?1", [id], |r| r.get::<_, Option<i64>>(0))
            .optional()?
            .flatten()
            .map(|d| d.max(0) as u64))
    }

    pub fn link_live(&self, photo_id: i64, video_id: i64) -> Result<()> {
        self.atomic(|| {
            self.conn.execute("UPDATE assets SET live_video_id=?2 WHERE id=?1", params![photo_id, video_id])?;
            self.conn.execute("UPDATE assets SET is_component=1 WHERE id=?1", params![video_id])?;
            Ok(())
        })
    }

    /// Elementi scelti per id (es. un gruppo sulla mappa), dal più recente.
    pub fn grid_ids(&self, ids: &[i64]) -> Result<Vec<GridItem>> {
        let json = serde_json::to_string(ids)?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT a.id, a.taken_at, COALESCE(a.width,0), COALESCE(a.height,0), a.kind,
                    a.favorite, a.live_video_id IS NOT NULL, a.adj_ver
             FROM assets a JOIN json_each(?1) j ON j.value = a.id
             WHERE a.trashed_at IS NULL ORDER BY a.taken_at DESC, a.id DESC",
        )?;
        let rows = stmt
            .query_map([json], |r| {
                let kind: String = r.get(4)?;
                Ok(GridItem(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, kind_static(&kind), r.get(5)?, r.get(6)?, r.get(7)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Tutti i blob con il loro codec (per la verifica di integrità).
    pub fn blobs(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare("SELECT hash, codec FROM blobs")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn all_asset_ids(&self) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare("SELECT id FROM assets")?;
        let rows = stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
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
        let rows = stmt.query_map([before], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Elimina definitivamente dal catalogo gli elementi indicati, con le loro
    /// parti (video Live, versione modificata importata). Restituisce i blob
    /// rimasti senza riferimenti, con la loro dimensione su disco: i file vanno
    /// poi cancellati dal chiamante.
    /// Elimina definitivamente gli elementi indicati **che sono nel cestino**
    /// (gli altri vengono ignorati). Restituisce gli id eliminati (quelli
    /// scelti, non le parti collegate) e i
    /// blob non più usati da nessuno.
    pub fn purge(&self, ids: &[i64]) -> Result<(Vec<i64>, Vec<FreedBlob>)> {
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
            // Parti collegate: clip delle Live Photo e render modificate.
            c.execute_batch(
                "INSERT OR IGNORE INTO purge_ids
                   SELECT live_video_id FROM assets WHERE id IN (SELECT id FROM purge_ids) AND live_video_id IS NOT NULL;
                 INSERT OR IGNORE INTO purge_ids
                   SELECT r.id FROM assets r JOIN assets a ON r.hash = a.edited_hash
                   WHERE a.id IN (SELECT id FROM purge_ids) AND r.is_component = 1;",
            )?;
            let hashes: Vec<String> = {
                let mut st = c.prepare(
                    "SELECT hash FROM assets WHERE id IN (SELECT id FROM purge_ids)
                     UNION SELECT edited_hash FROM assets WHERE id IN (SELECT id FROM purge_ids) AND edited_hash IS NOT NULL",
                )?;
                let v = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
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
                if let Some(sz) = size {
                    freed.push((h, sz as u64));
                }
            }
            Ok((purged, freed))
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
        let base = "SELECT a.id, a.taken_at, COALESCE(a.width,0), COALESCE(a.height,0), a.kind,
                           a.favorite, a.live_video_id IS NOT NULL, a.adj_ver FROM assets a";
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
        let map = |r: &rusqlite::Row| -> rusqlite::Result<GridItem> {
            let kind: String = r.get(4)?;
            Ok(GridItem(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, kind_static(&kind), r.get(5)?, r.get(6)?, r.get(7)?))
        };
        let rows = match arg {
            Some(id) => stmt.query_map([id], map)?.collect::<rusqlite::Result<Vec<_>>>()?,
            None => stmt.query_map([], map)?.collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(rows)
    }

    /// Ricerca libera. Ogni parola deve corrispondere (AND): un anno ("2023"),
    /// un mese ("agosto"), un tipo ("video", "raw", "screenshot", "preferiti"),
    /// oppure testo cercato all'inizio delle parole di nome file, titolo,
    /// didascalia, fotocamera/obiettivo e nome degli album.
    pub fn search(&self, query: &str) -> Result<Vec<GridItem>> {
        let mut sql = String::from(
            "SELECT a.id, a.taken_at, COALESCE(a.width,0), COALESCE(a.height,0), a.kind,
                    a.favorite, a.live_video_id IS NOT NULL, a.adj_ver FROM assets a
             WHERE a.trashed_at IS NULL AND a.hidden=0 AND a.is_component=0",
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
            if w.len() == 4 && w.chars().all(|c| c.is_ascii_digit()) && (1826..=2200).contains(&w.parse::<i32>().unwrap_or(0)) {
                sql.push_str(" AND strftime('%Y', a.taken_at, 'unixepoch') = ?");
                args.push(w.to_string().into());
                continue;
            }
            let kind = match w {
                "video" | "filmati" | "filmato" => Some(" AND a.kind = 'video'"),
                "raw" => Some(" AND a.kind = 'raw'"),
                "screenshot" | "schermate" | "schermata" => Some(" AND a.screenshot = 1"),
                "preferiti" | "preferita" | "preferite" | "preferito" => Some(" AND a.favorite = 1"),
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
            let like = w.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            args.push(format!("%{like}%").into());
            args.push(format!("{like}%").into());
        }
        if !any {
            return Ok(vec![]);
        }
        sql.push_str(" ORDER BY a.taken_at DESC, a.id DESC LIMIT 20000");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| {
                let kind: String = r.get(4)?;
                Ok(GridItem(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, kind_static(&kind), r.get(5)?, r.get(6)?, r.get(7)?))
            })?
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
                        shot: ShotInfo { iso: r.get(28)?, exposure: r.get(29)?, fnumber: r.get(30)?, focal: r.get(31)? },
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
                let _ = self.conn.execute_batch("ROLLBACK TO atomic; RELEASE atomic");
                Err(e)
            }
        }
    }

    fn update_each(&self, sql: &str, ids: &[i64], f: impl Fn(&mut rusqlite::CachedStatement, i64) -> rusqlite::Result<usize>) -> Result<()> {
        self.atomic(|| {
            let mut stmt = self.conn.prepare_cached(sql)?;
            for &id in ids {
                f(&mut stmt, id)?;
            }
            Ok(())
        })
    }

    pub fn set_favorite(&self, ids: &[i64], fav: bool) -> Result<()> {
        self.update_each("UPDATE assets SET favorite=?2 WHERE id=?1", ids, |st, id| st.execute(params![id, fav]))
    }

    pub fn set_hidden(&self, ids: &[i64], hidden: bool) -> Result<()> {
        self.update_each("UPDATE assets SET hidden=?2 WHERE id=?1", ids, |st, id| st.execute(params![id, hidden]))
    }

    pub fn trash(&self, ids: &[i64], now: Option<i64>) -> Result<()> {
        self.update_each("UPDATE assets SET trashed_at=?2 WHERE id=?1", ids, |st, id| st.execute(params![id, now]))
    }

    pub fn set_adjustments(&self, id: i64, json: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE assets SET adjustments=?2, adj_ver=adj_ver+1 WHERE id=?1",
            params![id, json],
        )?;
        Ok(())
    }

    pub fn set_location(&self, ids: &[i64], lat: Option<f64>, lon: Option<f64>) -> Result<()> {
        self.update_each("UPDATE assets SET lat=?2, lon=?3 WHERE id=?1", ids, |st, id| st.execute(params![id, lat, lon]))
    }

    /// Titolo e didascalia (vuoti = nessuno).
    pub fn set_text(&self, id: i64, title: Option<&str>, caption: Option<&str>) -> Result<()> {
        let clean = |s: Option<&str>| s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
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
            Some(t) => self.update_each("UPDATE assets SET taken_at=?2 WHERE id=?1", ids, |st, id| st.execute(params![id, t])),
            None => self.update_each("UPDATE assets SET taken_at=taken_at+?2 WHERE id=?1", ids, |st, id| st.execute(params![id, shift])),
        }
    }

    pub fn set_screenshot(&self, ids: &[i64], value: bool) -> Result<()> {
        self.update_each("UPDATE assets SET screenshot=?2 WHERE id=?1", ids, |st, id| st.execute(params![id, value]))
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

    pub fn create_album(&self, name: &str, parent: Option<i64>, is_folder: bool, now: i64, source_uuid: Option<&str>) -> Result<i64> {
        if let Some(uuid) = source_uuid {
            if let Some(id) = self
                .conn
                .query_row("SELECT id FROM albums WHERE source_uuid=?1", [uuid], |r| r.get(0))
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
        self.conn.execute("UPDATE albums SET name=?2 WHERE id=?1", params![id, name])?;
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
            anyhow::ensure!(ok, "non si può spostare qui");
        }
        self.conn.execute("UPDATE albums SET parent_id=?2 WHERE id=?1", params![id, parent])?;
        Ok(())
    }

    pub fn album_sort(&self, album: i64) -> Result<AlbumSort> {
        let v: Option<i64> = self.conn.query_row("SELECT sort FROM albums WHERE id=?1", [album], |r| r.get(0)).optional()?;
        Ok(AlbumSort::from_i64(v.unwrap_or(0)))
    }

    pub fn set_album_sort(&self, album: i64, sort: AlbumSort) -> Result<()> {
        self.conn.execute("UPDATE albums SET sort=?2 WHERE id=?1", params![album, sort.to_i64()])?;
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
                let v = st.query_map([album], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
                v
            };
            // Se l'album era ordinato per data, si parte dall'ordine che l'utente vede.
            let sort = self.album_sort(album)?;
            if sort != AlbumSort::Manual {
                let shown: Vec<i64> = self.grid(Filter::Album(album))?.iter().map(|g| g.0).collect();
                let set: std::collections::HashSet<i64> = shown.iter().copied().collect();
                cur.retain(|x| !set.contains(x));
                let mut v = shown;
                v.extend(cur);
                cur = v;
            }
            let moving: std::collections::HashSet<i64> = ids.iter().copied().collect();
            cur.retain(|x| !moving.contains(x));
            let at = before.and_then(|b| cur.iter().position(|&x| x == b)).unwrap_or(cur.len());
            let tail = cur.split_off(at);
            cur.extend(ids.iter().copied().filter(|id| !tail.contains(id)));
            cur.extend(tail);
            let mut st = self.conn.prepare("UPDATE album_assets SET position=?3 WHERE album_id=?1 AND asset_id=?2")?;
            for (i, id) in cur.iter().enumerate() {
                st.execute(params![album, id, i as i64])?;
            }
            self.set_album_sort(album, AlbumSort::Manual)
        })
    }

    pub fn set_album_cover(&self, album: i64, asset: Option<i64>) -> Result<()> {
        self.conn.execute("UPDATE albums SET cover_id=?2 WHERE id=?1", params![album, asset])?;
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
        self.update_each("DELETE FROM album_assets WHERE album_id=?1 AND asset_id=?2", ids, |st, id| st.execute(params![album, id]))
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
    pub fn faces_pending(&self, version: i64, limit: usize) -> Result<Vec<i64>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id FROM assets WHERE faces_ver < ?1 AND kind != 'video' AND is_component = 0
               AND trashed_at IS NULL AND screenshot = 0 ORDER BY taken_at DESC LIMIT ?2",
        )?;
        let v = st.query_map(params![version, limit as i64], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(v)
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
        self.conn.execute("UPDATE assets SET faces_ver=?2 WHERE id=?1", params![asset, version])?;
        Ok(())
    }

    /// Salva i volti trovati in una foto (al posto di quelli automatici di
    /// un'analisi precedente). Restituisce gli id dei nuovi volti.
    pub fn save_faces(&self, asset: i64, version: i64, faces: &[crate::faces::Face]) -> Result<Vec<i64>> {
        self.atomic(|| {
            self.conn.execute("DELETE FROM faces WHERE asset_id=?1 AND manual=0", [asset])?;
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
            Ok(ids)
        })
    }

    /// Tutti i volti con il loro vettore, per il raggruppamento.
    pub fn face_vectors(&self) -> Result<Vec<FaceVec>> {
        let mut st = self.conn.prepare("SELECT id, person_id, manual, embedding FROM faces ORDER BY id")?;
        let v = st
            .query_map([], |r| {
                let b: Vec<u8> = r.get(3)?;
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, crate::faces::embedding_from_bytes(&b)))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Applica un raggruppamento: `assign` = (volto, persona); `new_groups` =
    /// gruppi di volti che diventano nuove persone senza nome.
    pub fn apply_clusters(&self, assign: &[(i64, i64)], new_groups: &[Vec<i64>], now: i64) -> Result<()> {
        self.atomic(|| {
            let mut st = self.conn.prepare_cached("UPDATE faces SET person_id=?2 WHERE id=?1 AND manual=0")?;
            for (f, p) in assign {
                st.execute(params![f, p])?;
            }
            for g in new_groups {
                self.conn.execute("INSERT INTO persons(created_at) VALUES (?1)", [now])?;
                let p = self.conn.last_insert_rowid();
                for f in g {
                    st.execute(params![f, p])?;
                }
            }
            self.drop_empty_persons()
        })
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
            .query_map([min_unnamed], |r| Ok(Person { id: r.get(0)?, name: r.get(1)?, count: r.get(2)?, face: r.get(3)? }))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Dà un nome a una persona. Se un'altra persona ha già quel nome, le due
    /// vengono unite: restituisce l'id di quella che resta.
    pub fn name_person(&self, id: i64, name: Option<&str>) -> Result<i64> {
        let name = name.map(str::trim).filter(|n| !n.is_empty());
        if let Some(n) = name {
            let other: Option<i64> = self
                .conn
                .query_row("SELECT id FROM persons WHERE name = ?1 COLLATE NOCASE AND id != ?2", params![n, id], |r| r.get(0))
                .optional()?;
            if let Some(o) = other {
                self.merge_persons(id, o)?;
                return Ok(o);
            }
        }
        self.conn.execute("UPDATE persons SET name=?2 WHERE id=?1", params![id, name])?;
        Ok(id)
    }

    /// Sposta tutti i volti di `from` in `into` ed elimina `from`.
    pub fn merge_persons(&self, from: i64, into: i64) -> Result<()> {
        if from == into {
            return Ok(());
        }
        self.atomic(|| {
            self.conn.execute("UPDATE faces SET person_id=?2, manual=1 WHERE person_id=?1", params![from, into])?;
            self.conn.execute("DELETE FROM persons WHERE id=?1", [from])?;
            Ok(())
        })
    }

    /// Nasconde (o rimostra) una persona dall'elenco.
    pub fn set_person_hidden(&self, id: i64, hidden: bool) -> Result<()> {
        self.conn.execute("UPDATE persons SET hidden=?2 WHERE id=?1", params![id, hidden])?;
        Ok(())
    }

    /// Assegna un volto a una persona. `None` = "non è questa persona": il
    /// volto resta senza persona e il raggruppamento automatico non lo riassegna.
    pub fn set_face_person(&self, face: i64, person: Option<i64>) -> Result<()> {
        self.atomic(|| {
            self.conn.execute("UPDATE faces SET person_id=?2, manual=1 WHERE id=?1", params![face, person])?;
            self.drop_empty_persons()
        })
    }

    /// Persona con quel nome (creata se non esiste).
    pub fn person_by_name(&self, name: &str, now: i64) -> Result<i64> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "nome vuoto");
        if let Some(id) = self
            .conn
            .query_row("SELECT id FROM persons WHERE name = ?1 COLLATE NOCASE", [name], |r| r.get(0))
            .optional()?
        {
            return Ok(id);
        }
        self.conn.execute("INSERT INTO persons(name, created_at) VALUES (?1, ?2)", params![name, now])?;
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
                Ok(FaceInfo { id: r.get(0)?, rect: [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?], person_id: r.get(5)?, name: r.get(6)? })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Foto e riquadro di un volto (per ritagliarne l'immagine).
    pub fn face_rect(&self, face: i64) -> Result<Option<(i64, [f64; 4])>> {
        Ok(self
            .conn
            .query_row("SELECT asset_id, x, y, w, h FROM faces WHERE id=?1", [face], |r| {
                Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?]))
            })
            .optional()?)
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0)).optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn stats(&self) -> Result<Stats> {
        Ok(self.conn.query_row(
            "SELECT
               (SELECT COUNT(*) FROM assets WHERE is_component=0 AND trashed_at IS NULL AND hidden=0),
               (SELECT COUNT(*) FROM assets WHERE kind='image' AND is_component=0 AND trashed_at IS NULL AND hidden=0),
               (SELECT COUNT(*) FROM assets WHERE kind='video' AND is_component=0 AND trashed_at IS NULL AND hidden=0),
               (SELECT COUNT(*) FROM assets WHERE kind='raw' AND trashed_at IS NULL AND hidden=0),
               (SELECT COALESCE(SUM(orig_size),0) FROM blobs),
               (SELECT COALESCE(SUM(stored_size),0) FROM blobs),
               (SELECT COUNT(*) FROM assets WHERE lat IS NOT NULL AND trashed_at IS NULL AND hidden=0 AND is_component=0)",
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

/// Mese da un nome in italiano o inglese (anche abbreviato: "ago", "aug").
fn month_number(w: &str) -> Option<u32> {
    const IT: [&str; 12] = ["gennaio", "febbraio", "marzo", "aprile", "maggio", "giugno", "luglio", "agosto", "settembre", "ottobre", "novembre", "dicembre"];
    const EN: [&str; 12] = ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];
    // Nome intero oppure abbreviazione di 3 lettere ("ago", "dic").
    let find = |names: &[&str; 12]| {
        names.iter().position(|n| *n == w || (w.len() == 3 && n.starts_with(w)))
    };
    find(&IT).or_else(|| find(&EN)).map(|i| i as u32 + 1)
}

/// Cartella dei backup del catalogo, accanto a `library.db`.
pub fn backup_dir(db_path: &Path) -> std::path::PathBuf {
    db_path.parent().unwrap_or(Path::new(".")).join("backups")
}

/// Quanti backup automatici tenere (i più vecchi vengono eliminati).
pub const BACKUPS_KEPT: usize = 7;

fn backup_to(conn: &Connection, dir: &Path, label: &str) -> Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let dest = dir.join(format!("library-{stamp}-{label}.db"));
    let tmp = dir.join(format!(".library-{stamp}-{label}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    conn.execute("VACUUM INTO ?1", [tmp.to_string_lossy()])?;
    std::fs::rename(&tmp, &dest)?;
    // Rotazione: solo quelli automatici ("giornaliero"); gli altri restano.
    let mut daily: Vec<_> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("-giornaliero.db")))
        .collect();
    daily.sort();
    while daily.len() > BACKUPS_KEPT {
        let _ = std::fs::remove_file(daily.remove(0));
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purge_remembers_apple_items_and_keeps_shared_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.insert_blob("orig", "raw", 10, 10).unwrap();
        db.insert_blob("render", "raw", 5, 5).unwrap();
        let mk = |h: &str| NewAsset { hash: h.into(), kind: "image".into(), filename: "a.jpg".into(), ext: "jpg".into(), taken_at: 5, ..Default::default() };
        let (id, _) = db.insert_asset(&mk("orig"), 0).unwrap();
        let (rid, _) = db.insert_asset(&mk("render"), 0).unwrap();
        db.set_edited(id, "render", "jpg").unwrap();
        db.conn.execute("UPDATE assets SET is_component=1 WHERE id=?1", [rid]).unwrap();
        db.map_source("applephotos", "UUID-1", id).unwrap();
        let al = db.create_album("Mare", None, false, 0, None).unwrap();
        db.add_to_album(al, &[id]).unwrap();

        // Fuori dal cestino non si elimina nulla.
        let (n, freed) = db.purge(&[id]).unwrap();
        assert_eq!((n.len(), freed.len()), (0, 0));
        assert!(db.asset(id).unwrap().is_some());
        db.trash(&[id], Some(1)).unwrap();

        let (n, freed) = db.purge(&[id]).unwrap();
        assert_eq!(n, [id]);
        let mut hs: Vec<_> = freed.iter().map(|(h, _)| h.as_str()).collect();
        hs.sort();
        assert_eq!(hs, ["orig", "render"], "originale e modifica liberati");
        assert!(db.asset(rid).unwrap().is_none(), "la render modificata se ne va con la foto");
        assert!(db.is_tombstoned("applephotos", "UUID-1").unwrap());
        assert!(db.source_asset("applephotos", "UUID-1").unwrap().is_none());
        assert_eq!(db.grid(Filter::Album(al)).unwrap().len(), 0);
    }

    #[test]
    fn albums_reference_without_duplication() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.insert_blob("h1", "raw", 10, 10).unwrap();
        let a = NewAsset { hash: "h1".into(), kind: "image".into(), filename: "a.jpg".into(), ext: "jpg".into(), taken_at: 5, ..Default::default() };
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
        let n: i64 = db.conn.query_row("SELECT count(*) FROM album_assets WHERE asset_id=?1", [id], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        db.delete_album(al1).unwrap();
        assert_eq!(db.grid(Filter::All).unwrap().len(), 1);
        assert_eq!(db.stats().unwrap().orig_bytes, 10);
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
        let v: String = db.conn.query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION.to_string());
        let backups: Vec<_> = std::fs::read_dir(backup_dir(&path)).unwrap().flatten().collect();
        assert_eq!(backups.len(), 1, "un backup prima della migrazione");
        assert!(backups[0].file_name().to_string_lossy().contains(&format!("prima-della-v{SCHEMA_VERSION}")));
        // Il backup è il catalogo v1, apribile.
        let old = Db::open_reader(&backups[0].path()).unwrap();
        let ov: String = old.conn.query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0)).unwrap();
        assert_eq!(ov, "1");
        // Screenshot riconosciuto dal PNG senza fotocamera.
        assert_eq!(db.grid(Filter::Screenshots).unwrap().iter().map(|g| g.0).collect::<Vec<_>>(), [2]);
        // Ricerca su dati già presenti.
        let ids = |q: &str| db.search(q).unwrap().iter().map(|g| g.0).collect::<Vec<_>>();
        assert_eq!(ids("positano"), [1]);
        assert_eq!(ids("canon"), [1]);
        assert_eq!(ids("costiera"), [1], "nome dell'album");
        assert_eq!(ids("img_004"), [2, 1]);
        assert_eq!(ids("tramonto 2023"), [1]);
        assert_eq!(ids("tramonto 2022"), Vec::<i64>::new());
        assert_eq!(ids("agosto"), [1]);
        assert_eq!(ids("screenshot"), [2]);
        assert_eq!(ids("\"*) OR"), Vec::<i64>::new(), "la sintassi FTS dell'utente non rompe la query");
        // Riaprire non rifà la migrazione né altri backup.
        drop(db);
        Db::open(&path).unwrap();
        assert_eq!(std::fs::read_dir(backup_dir(&path)).unwrap().count(), 1);
    }

    #[test]
    fn search_follows_edits_and_new_items() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.insert_blob("h1", "raw", 1, 1).unwrap();
        let a = NewAsset { hash: "h1".into(), kind: "image".into(), filename: "DSC_1.JPG".into(), ext: "jpg".into(), taken_at: 5, ..Default::default() };
        let (id, _) = db.insert_asset(&a, 0).unwrap();
        assert_eq!(db.search("dsc").unwrap().len(), 1);
        db.set_text(id, Some("Compleanno di Anna"), Some("torta")).unwrap();
        assert_eq!(db.search("anna").unwrap().len(), 1);
        assert_eq!(db.search("torta").unwrap().len(), 1);
        db.set_text(id, None, None).unwrap();
        assert!(db.search("anna").unwrap().is_empty());
        db.conn.execute("UPDATE assets SET trashed_at=1 WHERE id=?1", [id]).unwrap();
        assert!(db.search("dsc").unwrap().is_empty(), "il cestino non compare nella ricerca");
    }

    #[test]
    fn screenshot_heuristics() {
        assert!(looks_like_screenshot("Schermata 2024-01-02 alle 10.00.00.png", "png", None, None));
        assert!(looks_like_screenshot("Screenshot_20240101-101010.jpg", "jpg", None, None));
        assert!(looks_like_screenshot("IMG_0001.PNG", "png", None, None));
        assert!(looks_like_screenshot("IMG_0001.JPG", "jpg", Some("Apple"), Some("Screenshot")));
        assert!(!looks_like_screenshot("IMG_0001.JPG", "jpg", Some("Apple"), None));
        assert!(!looks_like_screenshot("logo.png", "png", Some("Canon"), None));
    }

    #[test]
    fn folders_covers_and_original_version() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let folder = db.create_album("Viaggi", None, true, 0, None).unwrap();
        let sub = db.create_album("Europa", Some(folder), true, 0, None).unwrap();
        let al = db.create_album("Parigi", Some(sub), false, 0, None).unwrap();
        assert!(db.move_album(folder, Some(sub)).is_err(), "una cartella non va dentro se stessa");
        assert!(db.move_album(sub, Some(al)).is_err(), "solo dentro una cartella");
        db.move_album(al, Some(folder)).unwrap();
        // Eliminando una cartella il contenuto sale di livello.
        db.delete_album(folder).unwrap();
        let list = db.albums().unwrap();
        assert_eq!(list.iter().find(|a| a.id == al).unwrap().parent_id, None);
        assert_eq!(list.iter().find(|a| a.id == sub).unwrap().parent_id, None);

        db.insert_blob("o", "raw", 1, 1).unwrap();
        db.insert_blob("e", "raw", 1, 1).unwrap();
        let mk = |h: &str, t: i64| NewAsset { hash: h.into(), kind: "image".into(), filename: "a.jpg".into(), ext: "jpg".into(), taken_at: t, ..Default::default() };
        let (a, _) = db.insert_asset(&mk("o", 10), 0).unwrap();
        db.insert_blob("o2", "raw", 1, 1).unwrap();
        let (b, _) = db.insert_asset(&mk("o2", 20), 0).unwrap();
        db.add_to_album(al, &[a, b]).unwrap();
        let cover = |db: &Db| db.albums().unwrap().into_iter().find(|x| x.id == al).unwrap().cover;
        assert_eq!(cover(&db), Some(b), "di base la più recente");
        db.set_album_cover(al, Some(a)).unwrap();
        assert_eq!(cover(&db), Some(a));
        db.trash(&[a], Some(1)).unwrap();
        assert_eq!(cover(&db), Some(b), "copertina nel cestino: si torna alla più recente");

        // Ordinamento: per data e personalizzato.
        db.trash(&[a], None).unwrap();
        let order = |db: &Db| db.grid(Filter::Album(al)).unwrap().iter().map(|g| g.0).collect::<Vec<_>>();
        db.set_album_sort(al, AlbumSort::Oldest).unwrap();
        assert_eq!(order(&db), vec![a, b]);
        db.reorder_album(al, &[b], Some(a)).unwrap();
        assert_eq!(order(&db), vec![b, a]);
        assert_eq!(db.album_sort(al).unwrap(), AlbumSort::Manual);
        db.reorder_album(al, &[b], None).unwrap();
        assert_eq!(order(&db), vec![a, b]);

        db.set_edited(b, "e", "jpg").unwrap();
        assert_eq!(db.asset(b).unwrap().unwrap().edited_hash.as_deref(), Some("e"));
        db.set_use_original(b, true).unwrap();
        let d = db.asset(b).unwrap().unwrap();
        assert!(d.edited_hash.is_none() && d.has_apple_edit);
    }

    #[test]
    fn newer_catalog_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        Db::open(&path).unwrap().conn.execute("UPDATE meta SET value='99' WHERE key='schema_version'", []).unwrap();
        assert!(Db::open(&path).is_err());
    }

    #[test]
    fn ids_are_never_reused_after_purge() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let mk = |h: &str| NewAsset { hash: h.into(), kind: "image".into(), filename: "a.jpg".into(), ext: "jpg".into(), taken_at: 5, ..Default::default() };
        db.insert_blob("h1", "raw", 1, 1).unwrap();
        db.insert_blob("h2", "raw", 1, 1).unwrap();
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
        db.insert_blob("h1", "raw", 10, 10).unwrap();
        let a = NewAsset { hash: "h1".into(), kind: "image".into(), filename: "a.jpg".into(), ext: "jpg".into(), taken_at: 5, favorite: true, ..Default::default() };
        let (id, _) = db.insert_asset(&a, 0).unwrap();
        let al = db.create_album("Mare", None, false, 0, None).unwrap();
        db.add_to_album(al, &[id]).unwrap();
        db.conn.execute("UPDATE assets SET hidden=1 WHERE id=?1", [id]).unwrap();
        assert!(db.grid(Filter::Favorites).unwrap().is_empty());
        assert!(db.grid(Filter::Album(al)).unwrap().is_empty());
        let album = db.albums().unwrap().into_iter().find(|x| x.id == al).unwrap();
        assert_eq!((album.count, album.cover), (0, None));
        assert_eq!(db.stats().unwrap().assets, 0);
        assert_eq!(db.grid(Filter::Hidden).unwrap().len(), 1);
    }
}
