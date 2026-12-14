//! Stato della copia di sicurezza, in `<libreria>/backup/state.db`: fuori
//! dal catalogo (non entra nei suoi backup e non si sfasa dopo un
//! ripristino). Contiene le destinazioni configurate, lo storico dei giri e
//! l'elenco di ciò che è già copiato e verificato. Se si perde, le
//! destinazioni vanno riaggiunte: la copia esistente si riconosce (il
//! primo giro chiede di subentrare, perché l'identificativo `writer` è
//! nuovo) e i file già presenti e identici si adottano senza ricaricarli.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Versione dello schema di `state.db` (`PRAGMA user_version`): una
/// versione più nuova, scritta da un'app più recente, non si apre.
const STATE_VERSION: i64 = 2;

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
    pending_deletes INTEGER NOT NULL DEFAULT 0,
    -- Impronta del catalogo copiato per ultimo (vedi `Library::catalog_mark`):
    -- se non è cambiato e la copia è completa, il giro non lo ricarica.
    catalog_mark  TEXT,
    -- Ultimo controllo degli originali presenti sulla destinazione.
    checked_at    INTEGER
);
CREATE TABLE IF NOT EXISTS objects (
    dest_id       TEXT NOT NULL REFERENCES destinations(id) ON DELETE CASCADE,
    name          TEXT NOT NULL,          -- percorso nella destinazione
    size          INTEGER NOT NULL,
    hash          TEXT NOT NULL,          -- BLAKE3 dei byte sulla destinazione
    stamp         TEXT,                   -- per riconoscere i cambi: copie di lavoro dimensione e data, originali formato e dimensione
    -- (v2: colonna `plain`, vedi `migrate`)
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
    #[serde(skip)]
    pub catalog_mark: Option<String>,
    #[serde(skip)]
    pub checked_at: Option<i64>,
}

/// Come è finito un giro (vedi [`State::run_ended`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd<'a> {
    /// Tutto copiato e verificato: la copia è aggiornata.
    Complete,
    /// Arrivato in fondo, ma qualcosa non è copiato (codice per
    /// l'interfaccia). Non fa scattare le attese tra i tentativi, ma la
    /// copia non conta come aggiornata.
    Incomplete(&'a str),
    /// Fermato dall'utente o dalla chiusura dell'app: non è un errore.
    Cancelled,
    /// Serve la conferma per subentrare: non è un errore della destinazione.
    TakeOver,
    Failed(&'a str),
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
    /// Hash dell'originale o percorso della copia di lavoro (`edits/…`);
    /// `None` per gli oggetti registrati prima della v2.
    pub plain: Option<String>,
}

/// Oggetto da registrare come copiato (vedi [`State::mark_done_many`]).
#[derive(Debug, Clone)]
pub struct Done {
    pub name: String,
    pub size: u64,
    pub hash: String,
    pub stamp: Option<String>,
    /// Vedi [`Object::plain`].
    pub plain: Option<String>,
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

/// Chiave in `meta` del numero dell'ultimo marcatore scritto su `dest`.
fn seq_key(dest: &str) -> String {
    format!("seq:{dest}")
}

fn new_id(conn: &Connection) -> Result<String> {
    Ok(conn.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))?)
}

/// Porta lo schema all'ultima versione, un passo alla volta. In una
/// transazione che prende subito il blocco: se l'app e il comando
/// `photobackup` aprono insieme, il secondo trova la versione già aggiornata.
fn migrate(conn: &Connection) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let v: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v < 2 {
        // Cosa contiene un oggetto: l'hash dell'originale o il percorso della
        // copia di lavoro. Nel formato repository il nome non lo dice.
        tx.execute_batch("ALTER TABLE objects ADD COLUMN plain TEXT;")?;
    }
    if v < STATE_VERSION {
        tx.execute_batch(&format!("PRAGMA user_version = {STATE_VERSION};"))?;
    }
    tx.commit()?;
    Ok(())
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
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(
            v <= STATE_VERSION,
            "stato della copia di sicurezza di una versione più recente ({v})"
        );
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        // Solo se serve: ogni scrittura prende il blocco, e l'app e il
        // comando `photobackup` possono aprire insieme.
        if v < STATE_VERSION {
            migrate(&conn)?;
        }
        // Se l'app e il comando `photobackup` aprono insieme per la prima
        // volta, vince il primo identificativo scritto e lo leggono entrambi.
        conn.execute(
            "INSERT OR IGNORE INTO meta VALUES ('writer', lower(hex(randomblob(16))))",
            [],
        )?;
        Ok(Self { conn })
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
            .optional()?)
    }

    /// Identificativo di questa installazione per questa libreria: si scrive
    /// nel marcatore della destinazione. Se lo trova diverso, qualcun altro
    /// (un altro computer, una copia della libreria) ci ha scritto.
    pub fn writer(&self) -> Result<String> {
        self.meta("writer")?.context("writer")
    }

    /// Numero dell'ultimo marcatore scritto da qui su `dest` (0 se mai).
    /// Una copia della cartella della libreria ha lo stesso `writer`: questo
    /// numero, che il marcatore porta con sé e cresce a ogni scrittura, è ciò
    /// che la tradisce quando l'altra copia scrive sulla stessa destinazione.
    pub fn marker_seq(&self, dest: &str) -> Result<u64> {
        match self.meta(&seq_key(dest))? {
            None => Ok(0),
            Some(v) => v
                .parse()
                .with_context(|| format!("numero del marcatore non valido: {v:?}")),
        }
    }

    /// Durevole prima di scrivere il marcatore (che lo è): dopo un'interruzione
    /// di corrente lo stato non deve restare indietro rispetto al marcatore,
    /// o il giro dopo chiederebbe un subentro che non serve.
    pub fn set_marker_seq(&self, dest: &str, seq: u64) -> Result<()> {
        self.conn.execute_batch("PRAGMA synchronous = FULL;")?;
        let res = self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![seq_key(dest), seq.to_string()],
        );
        self.conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
        res?;
        Ok(())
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
        // Una configurazione illeggibile non nasconde le altre destinazioni:
        // questa resta in elenco e il suo giro fallisce con un errore
        // visibile (percorso mancante).
        let config = serde_json::from_str(&config).unwrap_or_else(|e| {
            log::warn!("configurazione di una destinazione illeggibile: {e}");
            serde_json::Value::Null
        });
        Ok(Destination {
            id: r.get(0)?,
            kind: r.get(1)?,
            name: r.get(2)?,
            config,
            cloud: r.get(4)?,
            enabled: r.get(5)?,
            created_at: r.get(6)?,
            last_ok: r.get(7)?,
            last_error: r.get(8)?,
            last_error_at: r.get(9)?,
            failures: r.get(10)?,
            remaining: r.get(11)?,
            pending_deletes: r.get(12)?,
            catalog_mark: r.get(13)?,
            checked_at: r.get(14)?,
        })
    }

    const COLS: &'static str = "id, kind, name, config, cloud, enabled, created_at, last_ok,
        last_error, last_error_at, failures, remaining, pending_deletes, catalog_mark, checked_at";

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
        self.objects_where(dest, "")
    }

    /// Solo le copie di lavoro e gli oggetti già segnati come mancanti:
    /// quanto serve a un giro in cui il catalogo non è cambiato.
    pub fn objects_light(&self, dest: &str) -> Result<HashMap<String, Object>> {
        // Intervallo sul nome (usa la chiave primaria) invece di LIKE, che
        // ignorerebbe le maiuscole e leggerebbe tutte le righe.
        let mut m = self.objects_where(dest, "AND name >= 'edits/' AND name < 'edits0'")?;
        m.extend(self.objects_where(dest, "AND missing_since IS NOT NULL")?);
        Ok(m)
    }

    pub fn object_count(&self, dest: &str) -> Result<u64> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM objects WHERE dest_id=?1",
            [dest],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    fn objects_where(&self, dest: &str, filter: &str) -> Result<HashMap<String, Object>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT name, size, hash, stamp, missing_since, plain FROM objects WHERE dest_id=?1 {filter}"
        ))?;
        let v = st
            .query_map([dest], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    Object {
                        size: r.get::<_, i64>(1)? as u64,
                        hash: r.get(2)?,
                        stamp: r.get(3)?,
                        missing_since: r.get(4)?,
                        plain: r.get(5)?,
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
        plain: Option<&str>,
    ) -> Result<()> {
        self.mark_done_many(
            dest,
            &[Done {
                name: name.to_string(),
                size,
                hash: hash.to_string(),
                stamp: stamp.map(str::to_string),
                plain: plain.map(str::to_string),
            }],
        )
    }

    /// Più oggetti copiati e verificati, in una sola transazione.
    pub fn mark_done_many(&self, dest: &str, items: &[Done]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO objects(dest_id, name, size, hash, stamp, done_at, plain) VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(dest_id, name) DO UPDATE SET size=excluded.size, hash=excluded.hash,
                   stamp=excluded.stamp, done_at=excluded.done_at, missing_since=NULL,
                   plain=excluded.plain",
            )?;
            let t = now();
            for d in items {
                st.execute(params![dest, d.name, d.size as i64, d.hash, d.stamp, t, d.plain])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Dimentica gli oggetti indicati (non più sulla destinazione).
    pub fn forget_many(&self, dest: &str, names: &[String]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut st = tx.prepare_cached("DELETE FROM objects WHERE dest_id=?1 AND name=?2")?;
            for n in names {
                st.execute(params![dest, n])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_catalog_mark(&self, dest: &str, mark: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE destinations SET catalog_mark=?2 WHERE id=?1",
            params![dest, mark],
        )?;
        Ok(())
    }

    pub fn set_checked(&self, dest: &str, at: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE destinations SET checked_at=?2 WHERE id=?1",
            params![dest, at],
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
        // Insieme: mai un segno di "catalogo già copiato" senza oggetti.
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE destinations SET catalog_mark=NULL, checked_at=NULL WHERE id=?1",
            [dest],
        )?;
        tx.execute("DELETE FROM objects WHERE dest_id=?1", [dest])?;
        // Il numero del marcatore riparte da quello che si troverà.
        tx.execute("DELETE FROM meta WHERE key=?1", [seq_key(dest)])?;
        tx.commit()?;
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
               (SELECT id FROM runs WHERE dest_id=?1 ORDER BY id DESC LIMIT 200)",
            [dest],
        )?;
        Ok(id)
    }

    /// Fine di un giro. `remaining`: originali ancora da copiare, `None` se
    /// il giro si è fermato prima di contarli (resta il valore di prima).
    #[allow(clippy::too_many_arguments)]
    pub fn run_ended(
        &self,
        run: i64,
        dest: &str,
        uploaded: u64,
        bytes: u64,
        deleted: u64,
        remaining: Option<u64>,
        end: RunEnd,
    ) -> Result<()> {
        let t = now();
        let run_error = match end {
            RunEnd::Complete => None,
            RunEnd::Incomplete(c) | RunEnd::Failed(c) => Some(c),
            RunEnd::Cancelled => Some("cancelled"),
            RunEnd::TakeOver => Some("take_over"),
        };
        self.conn.execute(
            "UPDATE runs SET ended_at=?2, uploaded=?3, bytes=?4, deleted=?5, error=?6 WHERE id=?1",
            params![run, t, uploaded as i64, bytes as i64, deleted as i64, run_error],
        )?;
        if let Some(r) = remaining {
            self.conn.execute(
                "UPDATE destinations SET remaining=?2 WHERE id=?1",
                params![dest, r as i64],
            )?;
        }
        match end {
            RunEnd::Complete => {
                self.conn.execute(
                    "UPDATE destinations SET last_ok=?2, last_error=NULL, last_error_at=NULL, failures=0 WHERE id=?1",
                    params![dest, t],
                )?;
            }
            RunEnd::Incomplete(e) => {
                self.conn.execute(
                    "UPDATE destinations SET last_error=?2, last_error_at=?3, failures=0 WHERE id=?1",
                    params![dest, e, t],
                )?;
            }
            RunEnd::Failed(e) => {
                self.conn.execute(
                    "UPDATE destinations SET last_error=?2, last_error_at=?3, failures=failures+1 WHERE id=?1",
                    params![dest, e, t],
                )?;
            }
            RunEnd::Cancelled | RunEnd::TakeOver => {}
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
    fn a_state_from_a_newer_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        drop(State::open(dir.path()).unwrap());
        let c = Connection::open(state_path(dir.path())).unwrap();
        c.execute_batch(&format!("PRAGMA user_version = {};", STATE_VERSION + 1))
            .unwrap();
        drop(c);
        assert!(State::open(dir.path()).is_err());
    }

    #[test]
    fn a_version_1_state_is_migrated_and_keeps_its_objects() {
        let dir = tempfile::tempdir().unwrap();
        let p = state_path(dir.path());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let c = Connection::open(&p).unwrap();
        // Schema della v1 (senza `plain`) con un oggetto copiato.
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(
            "PRAGMA user_version = 1;
             INSERT INTO destinations(id, kind, name, config, created_at) VALUES ('d','folder','D','{}',0);
             INSERT INTO objects(dest_id, name, size, hash, done_at) VALUES ('d','originals/ab/x',3,'h',0);",
        )
        .unwrap();
        drop(c);
        let s = State::open(dir.path()).unwrap();
        let o = &s.objects("d").unwrap()["originals/ab/x"];
        assert_eq!((o.size, o.plain.as_deref()), (3, None));
        s.mark_done("d", "blobs/cd/y", 4, "h2", None, Some("hash")).unwrap();
        assert_eq!(s.objects("d").unwrap()["blobs/cd/y"].plain.as_deref(), Some("hash"));
        drop(s);
        // Riaprire non migra di nuovo.
        let s = State::open(dir.path()).unwrap();
        assert_eq!(s.object_count("d").unwrap(), 2);
    }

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
        s.mark_done(&d.id, "originals/ab/x", 3, "h", None, Some("x")).unwrap();
        s.set_missing(&d.id, &["originals/ab/x".into()], Some(5))
            .unwrap();
        assert_eq!(
            s.objects(&d.id).unwrap()["originals/ab/x"].missing_since,
            Some(5)
        );
        // Ricopiato: il segno di mancanza sparisce.
        s.mark_done(&d.id, "originals/ab/x", 3, "h", None, Some("x")).unwrap();
        assert_eq!(
            s.objects(&d.id).unwrap()["originals/ab/x"].missing_since,
            None
        );
        let run = s.run_started(&d.id).unwrap();
        s.run_ended(run, &d.id, 1, 3, 0, Some(0), RunEnd::Failed("rete"))
            .unwrap();
        let d2 = s.destination(&d.id).unwrap().unwrap();
        assert_eq!((d2.failures, d2.last_error.as_deref()), (1, Some("rete")));
        let run = s.run_started(&d.id).unwrap();
        s.run_ended(run, &d.id, 0, 0, 0, Some(0), RunEnd::Complete)
            .unwrap();
        let d3 = s.destination(&d.id).unwrap().unwrap();
        assert!(d3.last_ok.is_some() && d3.failures == 0 && d3.last_error.is_none());
        // Incompleto: niente "ultimo giro riuscito" nuovo, niente attese.
        let ok = d3.last_ok;
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let run = s.run_started(&d.id).unwrap();
        s.run_ended(run, &d.id, 0, 0, 0, Some(2), RunEnd::Incomplete("incomplete"))
            .unwrap();
        let d4 = s.destination(&d.id).unwrap().unwrap();
        assert_eq!((d4.last_ok, d4.failures, d4.remaining), (ok, 0, Some(2)));
        // Subentro e annullamento non sono errori; `None` non tocca `remaining`.
        for end in [RunEnd::TakeOver, RunEnd::Cancelled] {
            let run = s.run_started(&d.id).unwrap();
            s.run_ended(run, &d.id, 0, 0, 0, None, end).unwrap();
        }
        let d5 = s.destination(&d.id).unwrap().unwrap();
        assert_eq!((d5.failures, d5.remaining), (0, Some(2)));
        // Stesso writer alla riapertura.
        drop(s);
        let s = State::open(dir.path()).unwrap();
        assert_eq!(s.writer().unwrap(), w);
        s.remove_destination(&d.id).unwrap();
        assert!(s.objects(&d.id).unwrap().is_empty());
    }
}
