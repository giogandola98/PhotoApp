//! Stato della copia di sicurezza, in `<libreria>/backup/state.db`: fuori
//! dal catalogo (non entra nei suoi backup e non si sfasa dopo un
//! ripristino). È una cache di ciò che c'è sulla destinazione: se si perde,
//! si ricostruisce adottando la copia esistente.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS destinations (
    id            TEXT PRIMARY KEY,
    kind          TEXT NOT NULL,          -- folder (poi s3, ftp, sftp)
    name          TEXT NOT NULL,          -- nome mostrato
    config        TEXT NOT NULL,          -- JSON, senza segreti
    cloud         INTEGER NOT NULL DEFAULT 0,
    enabled       INTEGER NOT NULL DEFAULT 1,
    created_at    INTEGER NOT NULL,
    last_ok       INTEGER,                -- fine dell'ultimo giro completo
    last_error    TEXT,
    last_error_at INTEGER,
    failures      INTEGER NOT NULL DEFAULT 0,
    remaining     INTEGER,                -- originali ancora da copiare
    -- Eliminazioni sospese in attesa di conferma (troppe in un giro).
    pending_deletes INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS objects (
    dest_id       TEXT NOT NULL REFERENCES destinations(id) ON DELETE CASCADE,
    name          TEXT NOT NULL,          -- percorso nella destinazione
    size          INTEGER NOT NULL,
    hash          TEXT NOT NULL,          -- BLAKE3 dei byte sulla destinazione
    stamp         TEXT,                   -- per i file che cambiano: dimensione e data
    done_at       INTEGER NOT NULL,
    missing_since INTEGER,                -- non più nella libreria da allora
    PRIMARY KEY (dest_id, name)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS runs (
    id         INTEGER PRIMARY KEY,
    dest_id    TEXT NOT NULL REFERENCES destinations(id) ON DELETE CASCADE,
    started_at INTEGER NOT NULL,
    ended_at   INTEGER,
    uploaded   INTEGER NOT NULL DEFAULT 0,
    bytes      INTEGER NOT NULL DEFAULT 0,
    deleted    INTEGER NOT NULL DEFAULT 0,
    error      TEXT
);
CREATE INDEX IF NOT EXISTS runs_dest ON runs(dest_id, started_at DESC);
"#;

/// Destinazione configurata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Destination {
    pub id: String,
    pub kind: String,
    pub name: String,
    /// Configurazione (per `folder`: `{"path": ...}`), mai con password.
    pub config: serde_json::Value,
    /// Cartella sincronizzata dal cloud: si rilegge solo subito dopo aver
    /// scritto (vedi `cloud`).
    pub cloud: bool,
    pub enabled: bool,
    pub created_at: i64,
    pub last_ok: Option<i64>,
    pub last_error: Option<String>,
    pub last_error_at: Option<i64>,
    pub failures: i64,
    pub remaining: Option<i64>,
    pub pending_deletes: i64,
}

impl Destination {
    /// Cartella della copia per una destinazione `folder`.
    pub fn folder(&self) -> Option<PathBuf> {
        self.config.get("path")?.as_str().map(PathBuf::from)
    }
}

/// Oggetto già copiato e verificato.
#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    pub size: u64,
    pub hash: String,
    pub stamp: Option<String>,
    pub missing_since: Option<i64>,
}

pub struct State {
    conn: Connection,
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Percorso di `state.db` nella libreria.
pub fn state_path(library_root: &Path) -> PathBuf {
    library_root.join("backup").join("state.db")
}

fn new_id(conn: &Connection) -> Result<String> {
    Ok(conn.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))?)
}

impl State {
    pub fn open(library_root: &Path) -> Result<Self> {
        let path = state_path(library_root);
        std::fs::create_dir_all(path.parent().context("backup")?)?;
        Self::open_at(&path)
    }

    pub fn open_at(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        let s = Self { conn };
        if s.meta("writer")?.is_none() {
            let id = new_id(&s.conn)?;
            s.set_meta("writer", &id)?;
        }
        Ok(s)
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
            .optional()?)
    }

    fn set_meta(&self, key: &str, v: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, v],
        )?;
        Ok(())
    }

    /// Identificativo di questa installazione per questa libreria: si scrive
    /// nel marcatore della destinazione. Se lo trova diverso, qualcun altro
    /// (un altro computer, una copia della libreria) ci ha scritto.
    pub fn writer(&self) -> Result<String> {
        self.meta("writer")?.context("writer")
    }

    pub fn add_destination(
        &self,
        kind: &str,
        name: &str,
        config: &serde_json::Value,
        cloud: bool,
    ) -> Result<Destination> {
        let id = new_id(&self.conn)?;
        self.conn.execute(
            "INSERT INTO destinations(id, kind, name, config, cloud, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![id, kind, name, config.to_string(), cloud, now()],
        )?;
        self.destination(&id)?.context("destinazione appena creata")
    }

    fn row(r: &rusqlite::Row) -> rusqlite::Result<Destination> {
        let config: String = r.get(3)?;
        Ok(Destination {
            id: r.get(0)?,
            kind: r.get(1)?,
            name: r.get(2)?,
            config: serde_json::from_str(&config).unwrap_or(serde_json::Value::Null),
            cloud: r.get(4)?,
            enabled: r.get(5)?,
            created_at: r.get(6)?,
            last_ok: r.get(7)?,
            last_error: r.get(8)?,
            last_error_at: r.get(9)?,
            failures: r.get(10)?,
            remaining: r.get(11)?,
            pending_deletes: r.get(12)?,
        })
    }

    const COLS: &'static str = "id, kind, name, config, cloud, enabled, created_at, last_ok,
        last_error, last_error_at, failures, remaining, pending_deletes";

    pub fn destinations(&self) -> Result<Vec<Destination>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {} FROM destinations ORDER BY created_at",
            Self::COLS
        ))?;
        let v = st
            .query_map([], Self::row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    pub fn destination(&self, id: &str) -> Result<Option<Destination>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {} FROM destinations WHERE id=?1", Self::COLS),
                [id],
                Self::row,
            )
            .optional()?)
    }

    /// Toglie la destinazione dall'elenco. I dati sulla destinazione restano
    /// dove sono: rimuovere una destinazione non cancella mai la copia.
    pub fn remove_destination(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM destinations WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE destinations SET enabled=?2 WHERE id=?1",
            params![id, enabled],
        )?;
        Ok(())
    }

    pub fn set_cloud(&self, id: &str, cloud: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE destinations SET cloud=?2 WHERE id=?1",
            params![id, cloud],
        )?;
        Ok(())
    }

    pub fn objects(&self, dest: &str) -> Result<HashMap<String, Object>> {
        let mut st = self.conn.prepare(
            "SELECT name, size, hash, stamp, missing_since FROM objects WHERE dest_id=?1",
        )?;
        let v = st
            .query_map([dest], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    Object {
                        size: r.get::<_, i64>(1)? as u64,
                        hash: r.get(2)?,
                        stamp: r.get(3)?,
                        missing_since: r.get(4)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Oggetto copiato e verificato sulla destinazione.
    pub fn mark_done(
        &self,
        dest: &str,
        name: &str,
        size: u64,
        hash: &str,
        stamp: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO objects(dest_id, name, size, hash, stamp, done_at) VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(dest_id, name) DO UPDATE SET size=excluded.size, hash=excluded.hash,
               stamp=excluded.stamp, done_at=excluded.done_at, missing_since=NULL",
            params![dest, name, size as i64, hash, stamp, now()],
        )?;
        Ok(())
    }

    /// Segna (o toglie il segno) degli oggetti non più nella libreria.
    pub fn set_missing(&self, dest: &str, names: &[String], since: Option<i64>) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut st = tx.prepare_cached(
                "UPDATE objects SET missing_since=?3 WHERE dest_id=?1 AND name=?2",
            )?;
            for n in names {
                st.execute(params![dest, n, since])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn forget(&self, dest: &str, name: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM objects WHERE dest_id=?1 AND name=?2",
            params![dest, name],
        )?;
        Ok(())
    }

    /// La destinazione è stata svuotata (o non è più quella di prima): si
    /// dimentica tutto ciò che si credeva copiato.
    pub fn forget_all(&self, dest: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM objects WHERE dest_id=?1", [dest])?;
        Ok(())
    }

    pub fn run_started(&self, dest: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO runs(dest_id, started_at) VALUES (?1, ?2)",
            params![dest, now()],
        )?;
        let id = self.conn.last_insert_rowid();
        // Si tiene la storia degli ultimi 200 giri per destinazione.
        self.conn.execute(
            "DELETE FROM runs WHERE dest_id=?1 AND id NOT IN
               (SELECT id FROM runs WHERE dest_id=?1 ORDER BY started_at DESC LIMIT 200)",
            [dest],
        )?;
        Ok(id)
    }

    /// Fine di un giro: `error` se non è andato a buon fine (anche annullato).
    #[allow(clippy::too_many_arguments)]
    pub fn run_ended(
        &self,
        run: i64,
        dest: &str,
        uploaded: u64,
        bytes: u64,
        deleted: u64,
        remaining: Option<u64>,
        error: Option<&str>,
        complete: bool,
    ) -> Result<()> {
        let t = now();
        self.conn.execute(
            "UPDATE runs SET ended_at=?2, uploaded=?3, bytes=?4, deleted=?5, error=?6 WHERE id=?1",
            params![run, t, uploaded as i64, bytes as i64, deleted as i64, error],
        )?;
        if let Some(r) = remaining {
            self.conn.execute(
                "UPDATE destinations SET remaining=?2 WHERE id=?1",
                params![dest, r as i64],
            )?;
        }
        if complete {
            self.conn.execute(
                "UPDATE destinations SET last_ok=?2, last_error=NULL, last_error_at=NULL, failures=0 WHERE id=?1",
                params![dest, t],
            )?;
        } else if let Some(e) = error {
            self.conn.execute(
                "UPDATE destinations SET last_error=?2, last_error_at=?3, failures=failures+1 WHERE id=?1",
                params![dest, e, t],
            )?;
        }
        Ok(())
    }

    pub fn set_pending_deletes(&self, dest: &str, n: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE destinations SET pending_deletes=?2 WHERE id=?1",
            params![dest, n as i64],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_and_objects_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let s = State::open(dir.path()).unwrap();
        let w = s.writer().unwrap();
        assert_eq!(w.len(), 32);
        let d = s
            .add_destination(
                "folder",
                "Disco",
                &serde_json::json!({"path": "/Volumes/X/L.photoapp"}),
                false,
            )
            .unwrap();
        assert_eq!(d.folder().unwrap(), PathBuf::from("/Volumes/X/L.photoapp"));
        s.mark_done(&d.id, "originals/ab/x", 3, "h", None).unwrap();
        s.set_missing(&d.id, &["originals/ab/x".into()], Some(5))
            .unwrap();
        assert_eq!(
            s.objects(&d.id).unwrap()["originals/ab/x"].missing_since,
            Some(5)
        );
        // Ricopiato: il segno di mancanza sparisce.
        s.mark_done(&d.id, "originals/ab/x", 3, "h", None).unwrap();
        assert_eq!(
            s.objects(&d.id).unwrap()["originals/ab/x"].missing_since,
            None
        );
        let run = s.run_started(&d.id).unwrap();
        s.run_ended(run, &d.id, 1, 3, 0, Some(0), Some("rete"), false)
            .unwrap();
        let d2 = s.destination(&d.id).unwrap().unwrap();
        assert_eq!((d2.failures, d2.last_error.as_deref()), (1, Some("rete")));
        let run = s.run_started(&d.id).unwrap();
        s.run_ended(run, &d.id, 0, 0, 0, Some(0), None, true)
            .unwrap();
        let d3 = s.destination(&d.id).unwrap().unwrap();
        assert!(d3.last_ok.is_some() && d3.failures == 0 && d3.last_error.is_none());
        // Stesso writer alla riapertura.
        drop(s);
        let s = State::open(dir.path()).unwrap();
        assert_eq!(s.writer().unwrap(), w);
        s.remove_destination(&d.id).unwrap();
        assert!(s.objects(&d.id).unwrap().is_empty());
    }
}
