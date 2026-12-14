//! Cifratura della copia di sicurezza in formato repository (vedi
//! `docs/plan-0.1.6.md`, sezioni 2.7 e 2.13).
//!
//! - Ogni destinazione ha un'identità age X25519. I giri automatici cifrano
//!   con la sola chiave pubblica: la parte segreta serve solo per ripristino
//!   e verifica completa, e sulla destinazione sta solo protetta dalla
//!   password (`keys/<id>.age`, formato scrypt di age).
//! - Dall'identità si derivano due chiavi che restano in locale (nel
//!   portachiavi): `name_key`, per nomi degli oggetti che non dicono quali
//!   foto ci sono, e `mac_key`, che autentica manifesti e indici.
//! - Tutti i file si aprono anche con `age`/`rage` e l'identità (la chiave di
//!   recupero), senza PhotoApp.

use age::secrecy::{ExposeSecret, SecretString};
use anyhow::{bail, Context, Result};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::rc::Rc;
use std::str::FromStr;
use zeroize::Zeroize;

/// Contesti BLAKE3 delle chiavi derivate (non vanno mai cambiati: le copie
/// esistenti non si riconoscerebbero più).
const NAME_CONTEXT: &str = "PhotoApp 2026-12 backup object names";
const MAC_CONTEXT: &str = "PhotoApp 2026-12 backup manifest mac";

/// Fattore di lavoro scrypt (log2 N) accettato per la chiave protetta da
/// password: sotto il minimo la protezione è troppo debole (una destinazione
/// ostile potrebbe proporla), sopra il massimo lo sblocco non finirebbe mai.
const SCRYPT_MIN_LOG_N: u8 = 16;
const SCRYPT_MAX_LOG_N: u8 = 22;

/// Lunghezza minima della password della copia.
pub const MIN_PASSWORD_CHARS: usize = 10;

/// Chiavi di una destinazione cifrata disponibili ai giri automatici.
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
    // Mai le chiavi nei log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keys")
            .field("recipient", &self.recipient.to_string())
            .finish_non_exhaustive()
    }
}

impl Keys {
    /// Nuova identità per una destinazione: le chiavi per i giri e
    /// l'identità completa (da proteggere con la password e da mostrare come
    /// chiave di recupero).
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

    /// Chiavi salvate in locale: chiave pubblica (non segreta, nello stato
    /// della copia) e segreto locale (nel portachiavi, vedi
    /// [`Keys::local_secret`]).
    pub fn from_local(recipient: &str, secret: &SecretString) -> Result<Keys> {
        let recipient = age::x25519::Recipient::from_str(recipient)
            .map_err(|e| anyhow::anyhow!("chiave pubblica della copia non valida: {e}"))?;
        let mut bytes = [0u8; 64];
        if hex_decode(secret.expose_secret(), &mut bytes).is_none() {
            bail!("segreto locale della copia non valido");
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

    /// Segreto da tenere nel portachiavi: `name_key` e `mac_key` in esadecimale.
    pub fn local_secret(&self) -> SecretString {
        let mut s = String::with_capacity(128);
        for b in self.name_key.iter().chain(self.mac_key.iter()) {
            s.push_str(&format!("{b:02x}"));
        }
        SecretString::from(s)
    }

    /// Chiave pubblica (`age1…`), fissata in locale alla configurazione.
    pub fn recipient(&self) -> String {
        self.recipient.to_string()
    }

    /// Nome di un oggetto sulla destinazione: dall'esterno non si capisce
    /// quale originale o quale copia di lavoro contiene.
    pub fn object_name(&self, plain: &str) -> String {
        blake3::keyed_hash(&self.name_key, plain.as_bytes())
            .to_hex()
            .to_string()
    }

    /// MAC di un manifesto o di un indice.
    pub fn mac(&self, data: &[u8]) -> String {
        blake3::keyed_hash(&self.mac_key, data).to_hex().to_string()
    }

    /// Confronto a tempo costante (`blake3::Hash` lo garantisce).
    pub fn check_mac(&self, data: &[u8], mac: &str) -> bool {
        blake3::Hash::from_hex(mac).is_ok_and(|m| m == blake3::keyed_hash(&self.mac_key, data))
    }

    /// Lettore che restituisce i byte di `src` cifrati per questa
    /// destinazione (formato age).
    pub fn encrypt<'a>(&self, src: Box<dyn Read + 'a>) -> Result<EncryptingReader<'a>> {
        let enc = age::Encryptor::with_recipients(std::iter::once(
            &self.recipient as &dyn age::Recipient,
        ))
        .context("cifratura")?;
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

/// Controlla che l'identità corrisponda alla chiave pubblica fissata in locale.
pub fn identity_matches(id: &age::x25519::Identity, recipient: &str) -> bool {
    id.to_public().to_string() == recipient
}

/// Identità dalla chiave di recupero (`AGE-SECRET-KEY-1…`).
pub fn parse_recovery_key(s: &str) -> Result<age::x25519::Identity> {
    age::x25519::Identity::from_str(s.trim())
        .map_err(|_| anyhow::anyhow!("chiave di recupero non valida"))
}

/// Identità protetta dalla password, per `keys/<id>.age` sulla destinazione.
pub fn protect_identity(id: &age::x25519::Identity, password: &SecretString) -> Result<Vec<u8>> {
    if password.expose_secret().chars().count() < MIN_PASSWORD_CHARS {
        bail!(photocore::tr!(BackupPasswordShort, count = MIN_PASSWORD_CHARS));
    }
    let enc = age::Encryptor::with_user_passphrase(password.clone());
    let mut out = Vec::new();
    let mut w = enc.wrap_output(&mut out)?;
    w.write_all(id.to_string().expose_secret().as_bytes())?;
    w.finish()?;
    Ok(out)
}

/// Fattore di lavoro scrypt dall'intestazione (testuale) di un file age
/// protetto da password: riga `-> scrypt <sale> <log2 N>`.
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

/// Sblocca `keys/<id>.age` con la password. Rifiuta parametri scrypt fuori
/// dai limiti (vedi [`SCRYPT_MIN_LOG_N`]).
pub fn unlock_identity(data: &[u8], password: &SecretString) -> Result<age::x25519::Identity> {
    match scrypt_log_n(data) {
        Some(n) if (SCRYPT_MIN_LOG_N..=SCRYPT_MAX_LOG_N).contains(&n) => {}
        _ => bail!("chiave della copia con parametri non accettati"),
    }
    let mut id = age::scrypt::Identity::new(password.clone());
    id.set_max_work_factor(SCRYPT_MAX_LOG_N);
    let dec = age::Decryptor::new_buffered(data).context("chiave della copia illeggibile")?;
    let r = dec
        .decrypt(std::iter::once(&id as &dyn age::Identity))
        .map_err(|_| anyhow::anyhow!("password sbagliata"))?;
    let mut s = String::new();
    r.take(1024).read_to_string(&mut s)?;
    let out = parse_recovery_key(&s);
    s.zeroize();
    out
}

/// Lettore dei byte in chiaro di un file cifrato con l'identità.
pub fn decrypt<'a>(
    src: Box<dyn Read + 'a>,
    id: &age::x25519::Identity,
) -> Result<Box<dyn Read + 'a>> {
    let dec = age::Decryptor::new(src).context("file cifrato illeggibile")?;
    let r = dec
        .decrypt(std::iter::once(id as &dyn age::Identity))
        .map_err(|_| anyhow::anyhow!("file non decifrabile con questa chiave"))?;
    Ok(Box::new(r))
}

/// Buffer condiviso tra lo scrittore age e il lettore che lo svuota.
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

/// Cifra mentre si legge: le destinazioni ricevono un `Read` come per i
/// file in chiaro, senza file temporanei.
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
                // Fine della sorgente: l'ultimo blocco e l'autenticazione.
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
            assert_eq!(dec(&e, &id).unwrap(), data, "lunghezza {len}");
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
        assert!(dec(&e, &id).is_err(), "un file alterato non si decifra");
        // La chiave di recupero ricostruisce la stessa identità.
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
        // Parametri deboli proposti da una destinazione ostile.
        let mut r = age::scrypt::Recipient::new(pw("una password lunga"));
        r.set_work_factor(10);
        let e = age::Encryptor::with_recipients(std::iter::once(&r as &dyn age::Recipient))
            .unwrap();
        let mut weak = Vec::new();
        let mut w = e.wrap_output(&mut weak).unwrap();
        w.write_all(id.to_string().expose_secret().as_bytes()).unwrap();
        w.finish().unwrap();
        assert!(unlock_identity(&weak, &pw("una password lunga")).is_err());
    }
}
