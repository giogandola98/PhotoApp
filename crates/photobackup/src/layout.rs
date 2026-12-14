//! Come è organizzata una destinazione (vedi `docs/plan-0.1.6.md`, sezioni
//! 2.1 e 2.13).
//!
//! **Specchio** (cartella non cifrata): una libreria apribile, vedi `engine`.
//!
//! **Repository** (S3, cartella cifrata): niente si sovrascrive mai.
//! - `photoapp-repository.json`: descrizione, scritta una volta sola
//!   (libreria, destinazione, chiave pubblica se cifrato);
//! - `keys/identity.age`: l'identità protetta dalla password (solo se
//!   cifrato; scritta con la descrizione, vedi [`init_repository`]);
//! - `manifest/<numero>.json`: lo stato della copia, uno nuovo a ogni
//!   scrittura, vince il numero più alto; autenticato con il MAC se cifrato,
//!   e con l'impronta del catalogo e dell'indice a cui rimanda;
//! - `blobs/ab/<nome>`: gli originali (i byte memorizzati, cifrati se
//!   richiesto), con nomi che non dicono quale foto contengono;
//! - `edits/<nome>`: le copie di lavoro;
//! - `catalog/library-<UTC>.db.zst[.age]`: i cataloghi, compressi;
//! - `index/<millisecondi Unix, 15 cifre>.idx.zst[.age]`: elenco degli oggetti (nome, contenuto,
//!   dimensione), per il ripristino delle copie di lavoro.

use crate::crypto::Keys;
use crate::engine::{BackupError, Marker, FORMAT};
use crate::remote::Remote;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::io::Read;

pub const REPOSITORY: &str = "photoapp-repository.json";
/// Identità protetta dalla password (repository cifrato).
pub const IDENTITY: &str = "keys/identity.age";
const MANIFEST_DIR: &str = "manifest";
/// Manifesti tenuti sulla destinazione (gli altri si eliminano, se si può).
const MANIFESTS_KEPT: usize = 5;
/// Indici tenuti sulla destinazione.
pub const INDEXES_KEPT: usize = 3;
/// File di descrizione e manifesti si leggono da una destinazione non fidata.
const HEAD_MAX: u64 = 64 * 1024;

/// Formato della destinazione.
#[derive(Debug)]
pub enum Layout {
    Mirror,
    /// `None`: non cifrato, solo per scelta esplicita dell'utente.
    Repository(Option<Keys>),
}

/// Descrizione di un repository: non cambia mai.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Descriptor {
    format: u32,
    kind: String,
    library_id: String,
    destination_id: String,
    /// Chi l'ha creato: vale come primo scrittore finché non c'è un manifesto.
    writer: String,
    /// Chiave pubblica age; assente se il repository non è cifrato.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recipient: Option<String>,
    created_at: i64,
    app_version: String,
}

fn manifest_name(seq: u64) -> String {
    format!("{MANIFEST_DIR}/{seq:020}.json")
}

fn parse_manifest_name(n: &str) -> Option<u64> {
    let s = n.strip_suffix(".json")?;
    (s.len() == 20 && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// Byte autenticati di un manifesto: tutto tranne il MAC.
fn mac_input(m: &Marker) -> Result<Vec<u8>> {
    let mut m = m.clone();
    m.mac = None;
    Ok(serde_json::to_vec(&m)?)
}

/// Scrittore in memoria con un tetto: oltre, errore.
struct Capped {
    buf: Vec<u8>,
    cap: u64,
    over: bool,
}

impl std::io::Write for Capped {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if (self.buf.len() + b.len()) as u64 > self.cap {
            self.over = true;
            return Err(std::io::Error::other("file troppo grande"));
        }
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Legge un file piccolo (descrizione, manifesto) con un tetto alla dimensione.
fn get_small(remote: &dyn Remote, path: &str) -> Result<Option<Vec<u8>>> {
    match remote.stat(path)? {
        None => Ok(None),
        Some(n) if n > HEAD_MAX => Err(BackupError::BadMarker.into()),
        Some(_) => {
            // Il tetto vale anche durante la lettura: la dimensione dichiarata
            // può non essere quella che arriva.
            let mut w = Capped {
                buf: Vec::new(),
                cap: HEAD_MAX,
                over: false,
            };
            match remote.get(path, &mut w) {
                Ok(_) => Ok(Some(w.buf)),
                Err(_) if w.over => Err(BackupError::BadMarker.into()),
                Err(e) => Err(e),
            }
        }
    }
}

impl Layout {
    pub fn is_mirror(&self) -> bool {
        matches!(self, Layout::Mirror)
    }

    fn keys(&self) -> Option<&Keys> {
        match self {
            Layout::Repository(k) => k.as_ref(),
            Layout::Mirror => None,
        }
    }

    pub fn encrypted(&self) -> bool {
        self.keys().is_some()
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Layout::Mirror => "mirror",
            Layout::Repository(_) => "repository",
        }
    }

    /// Cartella degli originali (`<radice>/ab/<nome>`).
    pub fn blob_root(&self) -> &'static str {
        match self {
            Layout::Mirror => "originals",
            Layout::Repository(_) => "blobs",
        }
    }

    /// Nome sulla destinazione dell'originale con questo hash.
    pub fn blob_name(&self, hash: &str) -> String {
        let n = match self.keys() {
            Some(k) => k.object_name(hash),
            None => hash.to_string(),
        };
        format!("{}/{}/{n}", self.blob_root(), &n[..2])
    }

    /// Nome sulla destinazione della copia di lavoro `rel` (`edits/…`).
    pub fn edit_name(&self, rel: &str) -> String {
        match self.keys() {
            Some(k) => format!("edits/{}", k.object_name(rel)),
            None => rel.to_string(),
        }
    }

    /// Cartella dei cataloghi conservati.
    pub fn snapshot_dir(&self) -> &'static str {
        match self {
            Layout::Mirror => "backups",
            Layout::Repository(_) => "catalog",
        }
    }

    /// Estensione dei cataloghi conservati.
    pub fn snapshot_suffix(&self) -> &'static str {
        match self {
            Layout::Mirror => ".db",
            Layout::Repository(None) => ".db.zst",
            Layout::Repository(Some(_)) => ".db.zst.age",
        }
    }

    /// Estensione degli indici.
    pub fn index_suffix(&self) -> &'static str {
        if self.encrypted() {
            ".idx.zst.age"
        } else {
            ".idx.zst"
        }
    }

    /// Byte da inviare per un contenuto in chiaro: cifrati se serve.
    pub fn wrap<'a>(&self, src: Box<dyn Read + 'a>) -> Result<Box<dyn Read + 'a>> {
        match self.keys() {
            Some(k) => Ok(Box::new(k.encrypt(src)?)),
            None => Ok(src),
        }
    }

    /// `sent` byte sulla destinazione sono plausibili per un contenuto in
    /// chiaro di `plain` byte? Senza cifratura devono coincidere. Con age il
    /// corpo è fissato (nonce, contenuto e 16 byte per ogni blocco da 64 KiB),
    /// l'intestazione no: ha una voce di lunghezza casuale. Serve a
    /// riconoscere un oggetto già caricato quando lo stato locale è perso.
    pub fn plausible_sent_len(&self, plain: u64, sent: u64) -> bool {
        if !self.encrypted() {
            return sent == plain;
        }
        const BLOCK: u64 = 64 * 1024;
        let body = 16 + plain + 16 * plain.div_ceil(BLOCK).max(1);
        sent.checked_sub(body)
            .is_some_and(|header| (AGE_HEADER_MIN..=AGE_HEADER_MAX).contains(&header))
    }

    /// Una copia aperta come libreria (marcatore "staccata", anche accanto a
    /// quello vecchio non rinominato) non si tocca più. Solo lo specchio si
    /// apre come libreria.
    pub fn ensure_not_detached(&self, remote: &dyn Remote) -> Result<()> {
        if self.is_mirror() {
            crate::engine::ensure_not_detached(remote)?;
        }
        Ok(())
    }

    /// Stato della copia scritto sulla destinazione (marcatore dello
    /// specchio, manifesto più recente del repository); `None` se la
    /// destinazione non ne ha.
    pub fn read_head(&self, remote: &dyn Remote) -> Result<Option<Marker>> {
        if self.is_mirror() {
            return crate::engine::read_marker(remote);
        }
        let Some(raw) = get_small(remote, REPOSITORY)? else {
            return Ok(None);
        };
        let v: serde_json::Value =
            serde_json::from_slice(&raw).map_err(|_| BackupError::BadMarker)?;
        if v.get("format").and_then(|f| f.as_u64()).unwrap_or(0) > FORMAT as u64 {
            return Err(BackupError::TooNew.into());
        }
        let d: Descriptor = serde_json::from_value(v).map_err(|_| BackupError::BadMarker)?;
        if d.kind != "repository" {
            return Err(BackupError::BadMarker.into());
        }
        // La chiave è quella fissata in locale alla configurazione, mai
        // quella che dice la destinazione.
        if d.recipient != self.keys().map(Keys::recipient) {
            return Err(BackupError::KeyChanged.into());
        }
        let latest = remote
            .list(MANIFEST_DIR)?
            .into_iter()
            .filter_map(|(n, _)| parse_manifest_name(&n))
            .max();
        let Some(seq) = latest else {
            // Creato ma mai arrivato al primo manifesto.
            return Ok(Some(Marker {
                format: d.format,
                kind: d.kind,
                library_id: d.library_id,
                destination_id: d.destination_id,
                writer: d.writer,
                complete: false,
                updated_at: d.created_at,
                app_version: d.app_version,
                seq: 0,
                catalog: None,
                catalog_hash: None,
                index: None,
                index_hash: None,
                mac: None,
            }));
        };
        let raw = get_small(remote, &manifest_name(seq))?.ok_or(BackupError::BadMarker)?;
        // Versione prima del MAC: un manifesto di un'app più recente (campi
        // nuovi) è "troppo nuovo", non "alterato".
        let v: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| BackupError::BadMarker)?;
        if v.get("format").and_then(|f| f.as_u64()).unwrap_or(0) > FORMAT as u64 {
            return Err(BackupError::TooNew.into());
        }
        let m: Marker = serde_json::from_value(v).map_err(|_| BackupError::BadMarker)?;
        if let Some(k) = self.keys() {
            let ok = m
                .mac
                .as_deref()
                .is_some_and(|mac| mac_input(&m).is_ok_and(|b| k.check_mac(&b, mac)));
            if !ok {
                log::warn!("manifesto della copia non autentico: {}", manifest_name(seq));
                return Err(BackupError::BadMarker.into());
            }
        }
        // La destinazione locale può cambiare identificativo (ricollegata
        // dopo aver perso lo stato): la libreria no.
        if m.seq != seq || m.kind != "repository" || m.library_id != d.library_id || m.format > FORMAT {
            return Err(BackupError::BadMarker.into());
        }
        Ok(Some(m))
    }

    /// Scrive lo stato della copia: il marcatore dello specchio, o un nuovo
    /// manifesto (e la descrizione, la prima volta) del repository.
    pub fn write_head(&self, remote: &dyn Remote, m: &Marker) -> Result<()> {
        if self.is_mirror() {
            return crate::engine::write_marker(remote, m);
        }
        if remote.stat(REPOSITORY)?.is_none() {
            // Un repository cifrato nasce solo con la sua chiave protetta
            // dalla password (vedi `init_repository`): senza, chi perde il
            // computer non potrebbe più aprire la copia.
            if self.encrypted() {
                return Err(BackupError::NeedsSetup.into());
            }
            let d = Descriptor {
                format: FORMAT,
                kind: "repository".into(),
                library_id: m.library_id.clone(),
                destination_id: m.destination_id.clone(),
                writer: m.writer.clone(),
                recipient: self.keys().map(Keys::recipient),
                created_at: m.updated_at,
                app_version: m.app_version.clone(),
            };
            put_small(remote, REPOSITORY, &serde_json::to_vec_pretty(&d)?)?;
        }
        let mut m = m.clone();
        m.mac = match self.keys() {
            Some(k) => Some(k.mac(&mac_input(&m)?)),
            None => None,
        };
        put_small(remote, &manifest_name(m.seq), &serde_json::to_vec_pretty(&m)?)?;
        // I manifesti vecchi non servono più: se non si eliminano (blocco
        // degli oggetti sul bucket) restano, senza danni.
        let mut seqs: Vec<u64> = remote
            .list(MANIFEST_DIR)?
            .into_iter()
            .filter_map(|(n, _)| parse_manifest_name(&n))
            .filter(|&s| s < m.seq)
            .collect();
        seqs.sort_unstable_by(|a, b| b.cmp(a));
        for s in seqs.into_iter().skip(MANIFESTS_KEPT.saturating_sub(1)) {
            if let Err(e) = remote.delete(&manifest_name(s)) {
                log::info!("manifesto vecchio non eliminato ({s}): {e:#}");
            }
        }
        Ok(())
    }

    /// Il catalogo a cui rimanda lo stato della copia c'è (senza, la copia
    /// non si ripristina e il giro breve non si fa).
    pub fn catalog_present(&self, remote: &dyn Remote, head: Option<&Marker>) -> Result<bool> {
        match self {
            Layout::Mirror => Ok(remote.stat("library.db")?.is_some()),
            Layout::Repository(_) => match head.and_then(|m| m.catalog.as_deref()) {
                Some(c) => Ok(remote.stat(c)?.is_some()),
                None => Ok(false),
            },
        }
    }
}

/// Repository già creato: libreria e chiave pubblica dalla descrizione
/// (`None` se la destinazione non ne ha una).
pub fn describe(remote: &dyn Remote) -> Result<Option<(String, Option<String>)>> {
    let Some(raw) = get_small(remote, REPOSITORY)? else {
        return Ok(None);
    };
    let d: Descriptor = serde_json::from_slice(&raw).map_err(|_| BackupError::BadMarker)?;
    if d.kind != "repository" || d.format > FORMAT {
        return Err(BackupError::BadMarker.into());
    }
    Ok(Some((d.library_id, d.recipient)))
}

/// Crea un repository su una destinazione vuota: descrizione e, se cifrato,
/// l'identità protetta dalla password. Così la chiave è sulla destinazione
/// prima di qualsiasi foto.
pub fn init_repository(
    remote: &dyn Remote,
    library_id: &str,
    destination_id: &str,
    writer: &str,
    keys: Option<(&Keys, &[u8])>,
) -> Result<()> {
    if remote.stat(REPOSITORY)?.is_some() || !remote.is_empty()? {
        return Err(BackupError::NotEmpty.into());
    }
    if let Some((_, protected)) = keys {
        put_small(remote, IDENTITY, protected)?;
    }
    // Senza la descrizione la chiave da sola renderebbe la destinazione "non
    // vuota" per sempre: se la descrizione non arriva si toglie.
    let undo = |e: anyhow::Error| {
        if keys.is_some() {
            if let Err(e2) = remote.delete(IDENTITY) {
                log::warn!("chiave della copia non tolta dopo un errore: {e2:#}");
            }
        }
        e
    };
    let d = Descriptor {
        format: FORMAT,
        kind: "repository".into(),
        library_id: library_id.into(),
        destination_id: destination_id.into(),
        writer: writer.into(),
        recipient: keys.map(|(k, _)| k.recipient()),
        created_at: crate::state::now(),
        app_version: env!("CARGO_PKG_VERSION").into(),
    };
    put_small(remote, REPOSITORY, &serde_json::to_vec_pretty(&d)?).map_err(undo)
}

/// Identità protetta dalla password, letta da un repository esistente.
pub fn read_identity(remote: &dyn Remote) -> Result<Vec<u8>> {
    get_small(remote, IDENTITY)?.ok_or_else(|| BackupError::BadMarker.into())
}

/// Scrive un file piccolo e lo rilegge.
fn put_small(remote: &dyn Remote, path: &str, data: &[u8]) -> Result<()> {
    let (n, sent) = remote.put(path, &mut &data[..])?;
    if !remote.verify(path, n, &sent)? {
        bail!("{}: {path}", photocore::tr!(BackupVerifyFailed));
    }
    Ok(())
}

/// Intestazione di un file age con un destinatario X25519: righe fisse
/// (circa 200 byte) più la voce casuale ("grease"), al massimo qualche
/// centinaio di byte.
const AGE_HEADER_MIN: u64 = 150;
const AGE_HEADER_MAX: u64 = 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_encrypted_sizes_are_plausible() {
        let (k, _) = Keys::generate();
        let l = Layout::Repository(Some(k));
        for n in [0u64, 1, 65_535, 65_536, 65_537, 131_072, 300_000] {
            let data = vec![7u8; n as usize];
            // Più volte: l'intestazione cambia lunghezza a ogni cifratura.
            for _ in 0..20 {
                let mut out = Vec::new();
                l.wrap(Box::new(&data[..]))
                    .unwrap()
                    .read_to_end(&mut out)
                    .unwrap();
                let sent = out.len() as u64;
                assert!(l.plausible_sent_len(n, sent), "{n} byte, inviati {sent}");
                assert!(!l.plausible_sent_len(n + 65_536, sent));
                assert!(!l.plausible_sent_len(n, sent + 2048));
            }
        }
        assert!(Layout::Repository(None).plausible_sent_len(5, 5));
        assert!(!Layout::Repository(None).plausible_sent_len(5, 6));
    }

    #[test]
    fn names() {
        let h = "ab".repeat(32);
        assert_eq!(Layout::Mirror.blob_name(&h), format!("originals/ab/{h}"));
        assert_eq!(Layout::Repository(None).blob_name(&h), format!("blobs/ab/{h}"));
        let (k, _) = Keys::generate();
        let l = Layout::Repository(Some(k));
        let n = l.blob_name(&h);
        assert!(n.starts_with("blobs/") && !n.contains(&h));
        let e = l.edit_name("edits/12/foto.psd");
        assert!(e.starts_with("edits/") && !e.contains("foto"));
        assert_eq!(parse_manifest_name("00000000000000000042.json"), Some(42));
        assert_eq!(parse_manifest_name("42.json"), None);
    }

    #[test]
    fn small_reads_stop_at_the_cap() {
        use std::io::Write;
        let mut w = Capped {
            buf: Vec::new(),
            cap: 4,
            over: false,
        };
        w.write_all(b"1234").unwrap();
        assert!(w.write_all(b"5").is_err());
        assert!(w.over);
        assert_eq!(w.buf, b"1234");
    }

    #[test]
    fn a_failed_setup_leaves_the_destination_empty() {
        use crate::remote::fake::FakeRemote;
        use std::sync::atomic::Ordering;
        let r = FakeRemote::default();
        let (k, id) = Keys::generate();
        let pw = age::secrecy::SecretString::from("una password lunga".to_string());
        let protected = crate::crypto::protect_identity(&id, &pw).unwrap();
        // La chiave arriva, la descrizione no.
        r.fail_after_puts.store(1, Ordering::SeqCst);
        assert!(init_repository(&r, "lib", "d", "w", Some((&k, &protected[..]))).is_err());
        assert!(r.is_empty().unwrap());
        // Si può riprovare.
        r.fail_after_puts.store(0, Ordering::SeqCst);
        init_repository(&r, "lib", "d", "w", Some((&k, &protected[..]))).unwrap();
        assert!(describe(&r).unwrap().is_some());
    }

    #[test]
    fn a_manifest_from_a_newer_app_is_too_new_not_tampered() {
        let r = crate::remote::fake::FakeRemote::default();
        let (k, id) = Keys::generate();
        let pw = age::secrecy::SecretString::from("una password lunga".to_string());
        let protected = crate::crypto::protect_identity(&id, &pw).unwrap();
        init_repository(&r, "lib", "d", "w", Some((&k, &protected[..]))).unwrap();
        let l = Layout::Repository(Some(k));
        let raw = br#"{"format": 999, "campo_nuovo": 1}"#;
        r.put(&manifest_name(1), &mut &raw[..]).unwrap();
        let e = l.read_head(&r).unwrap_err();
        assert_eq!(crate::engine::error_code(&e), "too_new");
    }
}
