//! Encryption of the repository-format backup (see `docs/plan-0.1.6.md`,
//! sections 2.7 and 2.13).
//!
//! - Each destination has an age X25519 identity. Automatic rounds encrypt
//!   with the public key only: the secret part is needed only for restore
//!   and full verification, and on the destination it is stored only
//!   protected by the password (`keys/<id>.age`, age scrypt format).
//! - Two keys derived from the identity stay local (in the keychain):
//!   `name_key`, for object names that do not reveal which photos are
//!   there, and `mac_key`, which authenticates manifests and indexes.
//! - Every file can also be opened with `age`/`rage` and the identity (the
//!   recovery key), without PhotoApp.

use age::secrecy::{ExposeSecret, SecretString};
use anyhow::{bail, Context, Result};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::rc::Rc;
use std::str::FromStr;
use zeroize::Zeroize;

/// BLAKE3 contexts of the derived keys (must never change: existing backups
/// would no longer be recognized).
const NAME_CONTEXT: &str = "PhotoApp 2026-12 backup object names";
const MAC_CONTEXT: &str = "PhotoApp 2026-12 backup manifest mac";

/// Accepted scrypt work factor (log2 N) for the password-protected key:
/// below the minimum the protection is too weak (a hostile destination could
/// offer it), above the maximum unlocking would never finish.
const SCRYPT_MIN_LOG_N: u8 = 16;
const SCRYPT_MAX_LOG_N: u8 = 22;

/// Minimum length of the backup password.
pub const MIN_PASSWORD_CHARS: usize = 10;

/// Keys of an encrypted destination available to automatic rounds.
pub struct Keys {
    recipient: age::x25519::Recipient,
    name_key: [u8; 32],
    mac_key: [u8; 32],
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.name_key.zeroize();
        self.mac_key.zeroize();
    }
}

impl std::fmt::Debug for Keys {
    // Never the keys in logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keys")
            .field("recipient", &self.recipient.to_string())
            .finish_non_exhaustive()
    }
}

impl Keys {
    /// New identity for a destination: the keys for the rounds and the full
    /// identity (to protect with the password and to show as the recovery
    /// key).
    pub fn generate() -> (Keys, age::x25519::Identity) {
        let id = age::x25519::Identity::generate();
        (Keys::from_identity(&id), id)
    }

    pub fn from_identity(id: &age::x25519::Identity) -> Keys {
        let secret = id.to_string();
        let material = secret.expose_secret().as_bytes();
        Keys {
            recipient: id.to_public(),
            name_key: blake3::derive_key(NAME_CONTEXT, material),
            mac_key: blake3::derive_key(MAC_CONTEXT, material),
        }
    }

    /// Keys saved locally: public key (not secret, in the backup state) and
    /// local secret (in the keychain, see [`Keys::local_secret`]).
    pub fn from_local(recipient: &str, secret: &SecretString) -> Result<Keys> {
        let recipient = age::x25519::Recipient::from_str(recipient)
            .map_err(|e| anyhow::anyhow!("invalid backup public key: {e}"))?;
        let mut bytes = [0u8; 64];
        if hex_decode(secret.expose_secret(), &mut bytes).is_none() {
            bail!("invalid backup local secret");
        }
        let mut k = Keys {
            recipient,
            name_key: [0; 32],
            mac_key: [0; 32],
        };
        k.name_key.copy_from_slice(&bytes[..32]);
        k.mac_key.copy_from_slice(&bytes[32..]);
        bytes.zeroize();
        Ok(k)
    }

    /// Secret to keep in the keychain: `name_key` and `mac_key` in hex.
    pub fn local_secret(&self) -> SecretString {
        let mut s = String::with_capacity(128);
        for b in self.name_key.iter().chain(self.mac_key.iter()) {
            s.push_str(&format!("{b:02x}"));
        }
        SecretString::from(s)
    }

    /// Public key (`age1…`), pinned locally in the configuration.
    pub fn recipient(&self) -> String {
        self.recipient.to_string()
    }

    /// Name of an object on the destination: from outside one cannot tell
    /// which original or which working copy it holds.
    pub fn object_name(&self, plain: &str) -> String {
        blake3::keyed_hash(&self.name_key, plain.as_bytes())
            .to_hex()
            .to_string()
    }

    /// MAC of a manifest or an index.
    pub fn mac(&self, data: &[u8]) -> String {
        blake3::keyed_hash(&self.mac_key, data).to_hex().to_string()
    }

    /// Constant-time comparison (`blake3::Hash` guarantees it).
    pub fn check_mac(&self, data: &[u8], mac: &str) -> bool {
        blake3::Hash::from_hex(mac).is_ok_and(|m| m == blake3::keyed_hash(&self.mac_key, data))
    }

    /// Reader that returns the bytes of `src` encrypted for this
    /// destination (age format).
    pub fn encrypt<'a>(&self, src: Box<dyn Read + 'a>) -> Result<EncryptingReader<'a>> {
        let enc = age::Encryptor::with_recipients(std::iter::once(
            &self.recipient as &dyn age::Recipient,
        ))
        .context("encryption")?;
        let buf = Shared::default();
        let writer = enc.wrap_output(buf.clone())?;
        Ok(EncryptingReader {
            src,
            writer: Some(writer),
            buf,
            pos: 0,
            chunk: vec![0; 1 << 16],
        })
    }
}

/// Checks that the identity matches the locally pinned public key.
pub fn identity_matches(id: &age::x25519::Identity, recipient: &str) -> bool {
    id.to_public().to_string() == recipient
}

/// Identity from the recovery key (`AGE-SECRET-KEY-1…`).
pub fn parse_recovery_key(s: &str) -> Result<age::x25519::Identity> {
    age::x25519::Identity::from_str(s.trim()).map_err(|_| anyhow::anyhow!("invalid recovery key"))
}

/// Password-protected identity, for `keys/<id>.age` on the destination.
pub fn protect_identity(id: &age::x25519::Identity, password: &SecretString) -> Result<Vec<u8>> {
    if password.expose_secret().chars().count() < MIN_PASSWORD_CHARS {
        bail!(photocore::tr!(
            BackupPasswordShort,
            count = MIN_PASSWORD_CHARS
        ));
    }
    let enc = age::Encryptor::with_user_passphrase(password.clone());
    let mut out = Vec::new();
    let mut w = enc.wrap_output(&mut out)?;
    w.write_all(id.to_string().expose_secret().as_bytes())?;
    w.finish()?;
    Ok(out)
}

/// scrypt work factor from the (text) header of a password-protected age
/// file: line `-> scrypt <salt> <log2 N>`.
fn scrypt_log_n(data: &[u8]) -> Option<u8> {
    let head = String::from_utf8_lossy(&data[..data.len().min(512)]);
    let mut lines = head.lines();
    if lines.next()? != "age-encryption.org/v1" {
        return None;
    }
    let mut parts = lines.next()?.split(' ');
    if (parts.next()?, parts.next()?) != ("->", "scrypt") {
        return None;
    }
    let _salt = parts.next()?;
    parts.next()?.parse().ok()
}

/// Unlocks `keys/<id>.age` with the password. Refuses scrypt parameters out
/// of bounds (see [`SCRYPT_MIN_LOG_N`]).
pub fn unlock_identity(data: &[u8], password: &SecretString) -> Result<age::x25519::Identity> {
    match scrypt_log_n(data) {
        Some(n) if (SCRYPT_MIN_LOG_N..=SCRYPT_MAX_LOG_N).contains(&n) => {}
        _ => bail!("backup key with unaccepted parameters"),
    }
    let mut id = age::scrypt::Identity::new(password.clone());
    id.set_max_work_factor(SCRYPT_MAX_LOG_N);
    let dec = age::Decryptor::new_buffered(data).context("unreadable backup key")?;
    let r = dec
        .decrypt(std::iter::once(&id as &dyn age::Identity))
        .map_err(|_| anyhow::anyhow!("wrong password"))?;
    let mut s = String::new();
    r.take(1024).read_to_string(&mut s)?;
    let out = parse_recovery_key(&s);
    s.zeroize();
    out
}

/// Reader of the plaintext bytes of a file encrypted with the identity.
pub fn decrypt<'a>(
    src: Box<dyn Read + 'a>,
    id: &age::x25519::Identity,
) -> Result<Box<dyn Read + 'a>> {
    let dec = age::Decryptor::new(src).context("unreadable encrypted file")?;
    let r = dec
        .decrypt(std::iter::once(id as &dyn age::Identity))
        .map_err(|_| anyhow::anyhow!("file cannot be decrypted with this key"))?;
    Ok(Box::new(r))
}

/// Buffer shared between the age writer and the reader that drains it.
#[derive(Clone, Default)]
struct Shared(Rc<RefCell<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Encrypts while reading: destinations get a `Read` as for plaintext
/// files, with no temporary files.
pub struct EncryptingReader<'a> {
    src: Box<dyn Read + 'a>,
    writer: Option<age::stream::StreamWriter<Shared>>,
    buf: Shared,
    pos: usize,
    chunk: Vec<u8>,
}

impl Read for EncryptingReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            {
                let mut b = self.buf.0.borrow_mut();
                if self.pos < b.len() {
                    let n = out.len().min(b.len() - self.pos);
                    out[..n].copy_from_slice(&b[self.pos..self.pos + n]);
                    self.pos += n;
                    if self.pos == b.len() {
                        b.clear();
                        self.pos = 0;
                    }
                    return Ok(n);
                }
            }
            let Some(w) = self.writer.as_mut() else {
                return Ok(0);
            };
            let k = self.src.read(&mut self.chunk)?;
            if k == 0 {
                // End of the source: the last block and the authentication.
                if let Some(w) = self.writer.take() {
                    w.finish()?;
                }
            } else {
                w.write_all(&self.chunk[..k])?;
            }
        }
    }
}

fn hex_decode(s: &str, out: &mut [u8]) -> Option<()> {
    if s.len() != out.len() * 2 {
        return None;
    }
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pw(s: &str) -> SecretString {
        SecretString::from(s.to_string())
    }

    fn enc(keys: &Keys, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        keys.encrypt(Box::new(data))
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    fn dec(data: &[u8], id: &age::x25519::Identity) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        decrypt(Box::new(data), id)?.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn encrypt_decrypt_roundtrip_large_and_empty() {
        let (keys, id) = Keys::generate();
        for len in [0usize, 1, 65_535, 65_536, 200_000, 3 << 20] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let e = enc(&keys, &data);
            assert_ne!(e, data);
            assert_eq!(dec(&e, &id).unwrap(), data, "length {len}");
        }
    }

    #[test]
    fn wrong_identity_and_tampering_are_refused() {
        let (keys, id) = Keys::generate();
        let (_, other) = Keys::generate();
        let mut e = enc(&keys, b"dati della foto");
        assert!(dec(&e, &other).is_err());
        let last = e.len() - 1;
        e[last] ^= 1;
        assert!(dec(&e, &id).is_err(), "a tampered file does not decrypt");
        // The recovery key rebuilds the same identity.
        let again = parse_recovery_key(id.to_string().expose_secret()).unwrap();
        assert!(identity_matches(&again, &keys.recipient()));
    }

    #[test]
    fn local_keys_roundtrip_and_names_depend_on_the_key() {
        let (keys, id) = Keys::generate();
        let local = Keys::from_local(&keys.recipient(), &keys.local_secret()).unwrap();
        let derived = Keys::from_identity(&id);
        for k in [&local, &derived] {
            assert_eq!(k.object_name("abc"), keys.object_name("abc"));
            assert!(k.check_mac(b"m", &keys.mac(b"m")));
        }
        assert!(!keys.check_mac(b"n", &keys.mac(b"m")));
        assert!(!keys.check_mac(b"m", "zz"));
        let (other, _) = Keys::generate();
        assert_ne!(other.object_name("abc"), keys.object_name("abc"));
        assert!(Keys::from_local(&keys.recipient(), &pw("00")).is_err());
        assert!(!format!("{keys:?}").contains(keys.local_secret().expose_secret()));
    }

    #[test]
    fn password_protected_identity() {
        let (_, id) = Keys::generate();
        assert!(protect_identity(&id, &pw("corta")).is_err());
        let data = protect_identity(&id, &pw("una password lunga")).unwrap();
        assert!(scrypt_log_n(&data).is_some_and(|n| n >= SCRYPT_MIN_LOG_N));
        let back = unlock_identity(&data, &pw("una password lunga")).unwrap();
        assert!(identity_matches(&back, &id.to_public().to_string()));
        assert!(unlock_identity(&data, &pw("password sbagliata")).is_err());
        // Weak parameters offered by a hostile destination.
        let mut r = age::scrypt::Recipient::new(pw("una password lunga"));
        r.set_work_factor(10);
        let e =
            age::Encryptor::with_recipients(std::iter::once(&r as &dyn age::Recipient)).unwrap();
        let mut weak = Vec::new();
        let mut w = e.wrap_output(&mut weak).unwrap();
        w.write_all(id.to_string().expose_secret().as_bytes())
            .unwrap();
        w.finish().unwrap();
        assert!(unlock_identity(&weak, &pw("una password lunga")).is_err());
    }
}
