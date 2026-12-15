//! How a destination is organized (see `docs/plan-0.1.6.md`, sections 2.1
//! and 2.13).
//!
//! **Mirror** (unencrypted folder): an openable library, see `engine`.
//!
//! **Repository** (S3, encrypted folder): nothing is ever overwritten.
//! - `photoapp-repository.json`: description, written only once
//!   (library, destination, public key if encrypted);
//! - `keys/identity.age`: the password-protected identity (only if
//!   encrypted; written with the description, see [`init_repository`]);
//! - `manifest/<number>.json`: the backup state, a new one on every write,
//!   the highest number wins; authenticated with the MAC if encrypted, and
//!   with the hash of the catalog and index it points to;
//! - `blobs/ab/<name>`: the originals (the stored bytes, encrypted if
//!   requested), with names that do not reveal which photo they contain;
//! - `edits/<name>`: the working copies;
//! - `catalog/library-<UTC>.db.zst[.age]`: the catalogs, compressed;
//! - `index/<Unix milliseconds, 15 digits>.idx.zst[.age]`: list of objects (name, content,
//!   size), for restoring the working copies.

use crate::crypto::Keys;
use crate::engine::{BackupError, Marker, FORMAT};
use crate::remote::Remote;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::io::Read;

pub const REPOSITORY: &str = "photoapp-repository.json";
/// Password-protected identity (encrypted repository).
pub const IDENTITY: &str = "keys/identity.age";
const MANIFEST_DIR: &str = "manifest";
/// Manifests kept on the destination (the others are deleted, if possible).
const MANIFESTS_KEPT: usize = 5;
/// Indexes kept on the destination.
pub const INDEXES_KEPT: usize = 3;
/// Description and manifest files are read from an untrusted destination.
const HEAD_MAX: u64 = 64 * 1024;

/// Destination format.
#[derive(Debug)]
pub enum Layout {
    Mirror,
    /// `None`: not encrypted, only by explicit user choice.
    Repository(Option<Keys>),
}

/// Description of a repository: never changes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Descriptor {
    format: u32,
    kind: String,
    library_id: String,
    destination_id: String,
    /// Who created it: counts as the first writer until there is a manifest.
    writer: String,
    /// age public key; absent if the repository is not encrypted.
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

/// Authenticated bytes of a manifest: everything but the MAC.
fn mac_input(m: &Marker) -> Result<Vec<u8>> {
    let mut m = m.clone();
    m.mac = None;
    Ok(serde_json::to_vec(&m)?)
}

/// In-memory writer with a cap: beyond it, error.
struct Capped {
    buf: Vec<u8>,
    cap: u64,
    over: bool,
}

impl std::io::Write for Capped {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if (self.buf.len() + b.len()) as u64 > self.cap {
            self.over = true;
            return Err(std::io::Error::other("file too large"));
        }
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Reads a small file (description, manifest) with a size cap.
fn get_small(remote: &dyn Remote, path: &str) -> Result<Option<Vec<u8>>> {
    match remote.stat(path)? {
        None => Ok(None),
        Some(n) if n > HEAD_MAX => Err(BackupError::BadMarker.into()),
        Some(_) => {
            // The cap also applies while reading: the declared size may not
            // be what arrives.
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

    /// Folder of the originals (`<root>/ab/<name>`).
    pub fn blob_root(&self) -> &'static str {
        match self {
            Layout::Mirror => "originals",
            Layout::Repository(_) => "blobs",
        }
    }

    /// Name on the destination of the original with this hash.
    pub fn blob_name(&self, hash: &str) -> String {
        let n = match self.keys() {
            Some(k) => k.object_name(hash),
            None => hash.to_string(),
        };
        format!("{}/{}/{n}", self.blob_root(), &n[..2])
    }

    /// Name on the destination of the working copy `rel` (`edits/…`).
    pub fn edit_name(&self, rel: &str) -> String {
        match self.keys() {
            Some(k) => format!("edits/{}", k.object_name(rel)),
            None => rel.to_string(),
        }
    }

    /// Folder of the kept catalogs.
    pub fn snapshot_dir(&self) -> &'static str {
        match self {
            Layout::Mirror => "backups",
            Layout::Repository(_) => "catalog",
        }
    }

    /// Extension of the kept catalogs.
    pub fn snapshot_suffix(&self) -> &'static str {
        match self {
            Layout::Mirror => ".db",
            Layout::Repository(None) => ".db.zst",
            Layout::Repository(Some(_)) => ".db.zst.age",
        }
    }

    /// Extension of the indexes.
    pub fn index_suffix(&self) -> &'static str {
        if self.encrypted() {
            ".idx.zst.age"
        } else {
            ".idx.zst"
        }
    }

    /// Bytes to send for a plaintext content: encrypted if needed.
    pub fn wrap<'a>(&self, src: Box<dyn Read + 'a>) -> Result<Box<dyn Read + 'a>> {
        match self.keys() {
            Some(k) => Ok(Box::new(k.encrypt(src)?)),
            None => Ok(src),
        }
    }

    /// Are `sent` bytes on the destination plausible for a plaintext content
    /// of `plain` bytes? Without encryption they must match. With age the
    /// body is fixed (nonce, content and 16 bytes per 64 KiB block), the
    /// header is not: it has a stanza of random length. Used to recognize an
    /// object already uploaded when the local state is lost.
    pub fn plausible_sent_len(&self, plain: u64, sent: u64) -> bool {
        if !self.encrypted() {
            return sent == plain;
        }
        const BLOCK: u64 = 64 * 1024;
        let body = 16 + plain + 16 * plain.div_ceil(BLOCK).max(1);
        sent.checked_sub(body)
            .is_some_and(|header| (AGE_HEADER_MIN..=AGE_HEADER_MAX).contains(&header))
    }

    /// A backup opened as a library ("detached" marker, even next to the old
    /// not renamed one) is no longer touched. Only the mirror opens as a
    /// library.
    pub fn ensure_not_detached(&self, remote: &dyn Remote) -> Result<()> {
        if self.is_mirror() {
            crate::engine::ensure_not_detached(remote)?;
        }
        Ok(())
    }

    /// Backup state written on the destination (mirror marker, latest
    /// repository manifest); `None` if the destination has none.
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
        // The key is the one pinned locally in the configuration, never the
        // one the destination states.
        if d.recipient != self.keys().map(Keys::recipient) {
            return Err(BackupError::KeyChanged.into());
        }
        let latest = remote
            .list(MANIFEST_DIR)?
            .into_iter()
            .filter_map(|(n, _)| parse_manifest_name(&n))
            .max();
        let Some(seq) = latest else {
            // Created but never reached the first manifest.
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
        // Version before the MAC: a manifest from a newer app (new fields)
        // is "too new", not "tampered".
        let v: serde_json::Value =
            serde_json::from_slice(&raw).map_err(|_| BackupError::BadMarker)?;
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
                log::warn!("backup manifest not authentic: {}", manifest_name(seq));
                return Err(BackupError::BadMarker.into());
            }
        }
        // The local destination may change id (reconnected after losing the
        // state): the library may not.
        if m.seq != seq
            || m.kind != "repository"
            || m.library_id != d.library_id
            || m.format > FORMAT
        {
            return Err(BackupError::BadMarker.into());
        }
        Ok(Some(m))
    }

    /// Writes the backup state: the mirror marker, or a new repository
    /// manifest (and the description, the first time).
    pub fn write_head(&self, remote: &dyn Remote, m: &Marker) -> Result<()> {
        if self.is_mirror() {
            return crate::engine::write_marker(remote, m);
        }
        if remote.stat(REPOSITORY)?.is_none() {
            // An encrypted repository is created only with its
            // password-protected key (see `init_repository`): without it,
            // whoever loses the computer could no longer open the backup.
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
        put_small(
            remote,
            &manifest_name(m.seq),
            &serde_json::to_vec_pretty(&m)?,
        )?;
        // Old manifests are no longer needed: if they cannot be deleted
        // (object lock on the bucket) they stay, harmlessly.
        let mut seqs: Vec<u64> = remote
            .list(MANIFEST_DIR)?
            .into_iter()
            .filter_map(|(n, _)| parse_manifest_name(&n))
            .filter(|&s| s < m.seq)
            .collect();
        seqs.sort_unstable_by(|a, b| b.cmp(a));
        for s in seqs.into_iter().skip(MANIFESTS_KEPT.saturating_sub(1)) {
            if let Err(e) = remote.delete(&manifest_name(s)) {
                log::info!("old manifest not deleted ({s}): {e:#}");
            }
        }
        Ok(())
    }

    /// The catalog the backup state points to is present (without it, the
    /// backup cannot be restored and the short round is not done).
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

/// Repository already created: library and public key from the description
/// (`None` if the destination has none).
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

/// Creates a repository on an empty destination: description and, if
/// encrypted, the password-protected identity. So the key is on the
/// destination before any photo.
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
    // Without the description the key alone would make the destination
    // "not empty" forever: if the description does not arrive, remove it.
    let undo = |e: anyhow::Error| {
        if keys.is_some() {
            if let Err(e2) = remote.delete(IDENTITY) {
                log::warn!("backup key not removed after an error: {e2:#}");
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

/// Password-protected identity, read from an existing repository.
pub fn read_identity(remote: &dyn Remote) -> Result<Vec<u8>> {
    get_small(remote, IDENTITY)?.ok_or_else(|| BackupError::BadMarker.into())
}

/// Writes a small file and reads it back.
fn put_small(remote: &dyn Remote, path: &str, data: &[u8]) -> Result<()> {
    let (n, sent) = remote.put(path, &mut &data[..])?;
    if !remote.verify(path, n, &sent)? {
        bail!("{}: {path}", photocore::tr!(BackupVerifyFailed));
    }
    Ok(())
}

/// Header of an age file with one X25519 recipient: fixed lines (about 200
/// bytes) plus the random stanza ("grease"), at most a few hundred bytes.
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
            // Several times: the header length changes on every encryption.
            for _ in 0..20 {
                let mut out = Vec::new();
                l.wrap(Box::new(&data[..]))
                    .unwrap()
                    .read_to_end(&mut out)
                    .unwrap();
                let sent = out.len() as u64;
                assert!(l.plausible_sent_len(n, sent), "{n} bytes, sent {sent}");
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
        assert_eq!(
            Layout::Repository(None).blob_name(&h),
            format!("blobs/ab/{h}")
        );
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
        // The key arrives, the description does not.
        r.fail_after_puts.store(1, Ordering::SeqCst);
        assert!(init_repository(&r, "lib", "d", "w", Some((&k, &protected[..]))).is_err());
        assert!(r.is_empty().unwrap());
        // It can be retried.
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
