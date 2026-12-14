//! Tipi di destinazione e loro apertura, comuni all'app e al comando da
//! terminale. I segreti (chiave S3, chiavi locali della cifratura) non stanno
//! mai nello stato: li fornisce chi chiama, dal portachiavi del sistema.
//!
//! Tipi (`Destination::kind`) e configurazione (`Destination::config`):
//! - `folder`: specchio su cartella, `{"path"}`;
//! - `folder-encrypted`: repository cifrato su cartella, `{"path", "recipient"}`;
//! - `s3`: repository su S3, `{"s3": S3Config, "recipient"}`; senza
//!   `recipient` non è cifrato (solo per scelta esplicita).

use crate::crypto::{self, Keys};
use crate::engine::BackupError;
use crate::layout::{self, Layout};
use crate::remote::{FsRemote, Remote};
use crate::s3::{S3Config, S3Remote};
use crate::state::Destination;
use age::secrecy::SecretString;
use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::sync::Arc;

pub const FOLDER: &str = "folder";
pub const FOLDER_ENCRYPTED: &str = "folder-encrypted";
pub const S3: &str = "s3";

/// Segreti di una destinazione.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    /// Chiave segreta di accesso a S3.
    S3,
    /// Chiavi locali della cifratura (vedi [`Keys::local_secret`]).
    Keys,
}

impl SecretKind {
    pub fn account(self, dest: &str) -> String {
        match self {
            SecretKind::S3 => format!("{dest}:s3"),
            SecretKind::Keys => format!("{dest}:keys"),
        }
    }
}

/// Dove stanno i segreti (il portachiavi del sistema nell'app).
pub trait Secrets {
    fn get(&self, dest: &str, kind: SecretKind) -> Result<Option<SecretString>>;
    fn set(&self, dest: &str, kind: SecretKind, value: &SecretString) -> Result<()>;
    fn delete(&self, dest: &str, kind: SecretKind) -> Result<()>;
}

fn secret(secrets: &dyn Secrets, dest: &str, kind: SecretKind) -> Result<SecretString> {
    secrets
        .get(dest, kind)?
        .ok_or_else(|| BackupError::SecretMissing.into())
}

fn path_of(d: &Destination) -> Result<PathBuf> {
    d.folder().context("destinazione senza cartella")
}

/// Chiave pubblica fissata in locale per una destinazione cifrata.
pub fn recipient_of(d: &Destination) -> Option<String> {
    d.config.get("recipient")?.as_str().map(str::to_string)
}

pub fn s3_config(d: &Destination) -> Result<S3Config> {
    serde_json::from_value(d.config.get("s3").cloned().context("destinazione S3 senza configurazione")?)
        .context("configurazione S3 non valida")
}

/// Client S3 di una destinazione configurata (solo il segreto S3).
fn s3_remote(d: &Destination, secrets: &dyn Secrets) -> Result<S3Remote> {
    S3Remote::new(&s3_config(d)?, &secret(secrets, &d.id, SecretKind::S3)?)
}

/// Destinazione e formato di una destinazione configurata.
pub fn open(d: &Destination, secrets: &dyn Secrets) -> Result<(Arc<dyn Remote>, Layout)> {
    let keys = |d: &Destination| -> Result<Option<Keys>> {
        match recipient_of(d) {
            Some(r) => Ok(Some(Keys::from_local(&r, &secret(secrets, &d.id, SecretKind::Keys)?)?)),
            None => Ok(None),
        }
    };
    match d.kind.as_str() {
        FOLDER => Ok((Arc::new(FsRemote::new(path_of(d)?)), Layout::Mirror)),
        FOLDER_ENCRYPTED => {
            let k = keys(d)?.context("cartella cifrata senza chiave")?;
            Ok((Arc::new(FsRemote::new(path_of(d)?)), Layout::Repository(Some(k))))
        }
        S3 => Ok((Arc::new(s3_remote(d, secrets)?), Layout::Repository(keys(d)?))),
        k => bail!("tipo di destinazione sconosciuto: {k}"),
    }
}

/// Solo la destinazione, per il controllo di raggiungibilità.
pub fn remote(d: &Destination, secrets: &dyn Secrets) -> Result<Arc<dyn Remote>> {
    match d.kind.as_str() {
        FOLDER | FOLDER_ENCRYPTED => Ok(Arc::new(FsRemote::new(path_of(d)?))),
        // Solo il segreto S3: il ripristino non ha bisogno della chiave
        // locale (che può mancare), sblocca con la password.
        S3 => Ok(Arc::new(s3_remote(d, secrets)?)),
        _ => Ok(open(d, secrets)?.0),
    }
}

/// Come si prepara una destinazione in formato repository.
pub enum Setup {
    /// Destinazione vuota: nuovo repository, cifrato se c'è l'identità
    /// (appena creata: va salvata come chiave di recupero).
    New(Option<(Keys, age::x25519::Identity, Vec<u8>)>),
    /// Repository già creato da questa libreria (computer nuovo, stato
    /// perso): si ricollega, con le chiavi sbloccate dalla password.
    Existing(Option<Keys>),
}

/// Controlla la destinazione e prepara le chiavi. `password` serve per
/// cifrare (nuova) o sbloccare (esistente) la copia; `encrypt` dice se
/// l'utente vuole la cifratura (per una destinazione nuova).
pub fn prepare(
    remote: &dyn Remote,
    library_id: &str,
    encrypt: bool,
    password: Option<&SecretString>,
) -> Result<Setup> {
    remote.probe()?;
    match layout::describe(remote)? {
        None => {
            if !remote.is_empty()? {
                return Err(BackupError::NotEmpty.into());
            }
            if !encrypt {
                return Ok(Setup::New(None));
            }
            let pw = password.ok_or(BackupError::WrongPassword)?;
            let (keys, id) = Keys::generate();
            let protected = crypto::protect_identity(&id, pw)?;
            Ok(Setup::New(Some((keys, id, protected))))
        }
        Some((lib, _)) if lib != library_id => Err(BackupError::OtherLibrary.into()),
        // Copia esistente non cifrata: mai al posto di una cifrata richiesta
        // (la descrizione non è autenticata, chiunque può togliere la chiave).
        Some((_, None)) if encrypt => Err(BackupError::NotEncrypted.into()),
        Some((_, None)) => Ok(Setup::Existing(None)),
        Some((_, Some(recipient))) => {
            let pw = password.ok_or(BackupError::WrongPassword)?;
            let id = crypto::unlock_identity(&layout::read_identity(remote)?, pw)
                .map_err(|_| BackupError::WrongPassword)?;
            if !crypto::identity_matches(&id, &recipient) {
                return Err(BackupError::KeyChanged.into());
            }
            Ok(Setup::Existing(Some(Keys::from_identity(&id))))
        }
    }
}

/// Testo del file con la chiave di recupero.
pub fn recovery_file(id: &age::x25519::Identity, destination: &str) -> SecretString {
    use age::secrecy::ExposeSecret;
    SecretString::from(format!(
        "{}\n\n{}: {destination}\n\n{}\n",
        photocore::tr!(BackupRecoveryHeader),
        photocore::tr!(BackupRecoveryDestination),
        id.to_string().expose_secret()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::fake::FakeRemote;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct MemSecrets(Mutex<HashMap<String, String>>);
    impl Secrets for MemSecrets {
        fn get(&self, dest: &str, kind: SecretKind) -> Result<Option<SecretString>> {
            Ok(self.0.lock().unwrap().get(&kind.account(dest)).map(|s| SecretString::from(s.clone())))
        }
        fn set(&self, dest: &str, kind: SecretKind, value: &SecretString) -> Result<()> {
            use age::secrecy::ExposeSecret;
            self.0.lock().unwrap().insert(kind.account(dest), value.expose_secret().to_string());
            Ok(())
        }
        fn delete(&self, dest: &str, kind: SecretKind) -> Result<()> {
            self.0.lock().unwrap().remove(&kind.account(dest));
            Ok(())
        }
    }

    fn pw(s: &str) -> SecretString {
        SecretString::from(s.to_string())
    }

    #[test]
    fn prepare_new_then_reconnect_with_the_password() {
        let r = FakeRemote::default();
        let Setup::New(Some((keys, id, protected))) = prepare(&r, "lib", true, Some(&pw("una password lunga"))).unwrap() else {
            panic!("nuova destinazione cifrata")
        };
        layout::init_repository(&r, "lib", "d1", "w", Some((&keys, &protected))).unwrap();
        // Un'altra libreria non la riusa; una destinazione non vuota non si prende.
        assert_eq!(crate::engine::error_code(&prepare(&r, "altra", true, None).err().unwrap()), "other_library");
        let r2 = FakeRemote::default();
        r2.files.lock().unwrap().insert("x".into(), vec![1]);
        assert_eq!(crate::engine::error_code(&prepare(&r2, "lib", true, None).err().unwrap()), "not_empty");
        // Copia non cifrata: mai al posto di una cifrata richiesta.
        let plain = FakeRemote::default();
        crate::layout::init_repository(&plain, "lib", "d", "w", None).unwrap();
        assert_eq!(crate::engine::error_code(&prepare(&plain, "lib", true, Some(&pw("una password lunga"))).err().unwrap()), "not_encrypted");
        assert!(matches!(prepare(&plain, "lib", false, None).unwrap(), Setup::Existing(None)));
        // Ricollegata con la password: stesse chiavi.
        assert_eq!(
            crate::engine::error_code(&prepare(&r, "lib", true, Some(&pw("password sbagliata"))).err().unwrap()),
            "wrong_password"
        );
        let Setup::Existing(Some(again)) = prepare(&r, "lib", true, Some(&pw("una password lunga"))).unwrap() else {
            panic!("repository esistente")
        };
        assert_eq!(again.recipient(), keys.recipient());
        assert_eq!(again.object_name("x"), keys.object_name("x"));
        let text = recovery_file(&id, "Disco");
        use age::secrecy::ExposeSecret;
        assert!(text.expose_secret().contains("AGE-SECRET-KEY-1"));
    }

    #[test]
    fn open_needs_the_secrets() {
        let s = MemSecrets::default();
        let (keys, _) = Keys::generate();
        let d = Destination {
            id: "d".into(),
            kind: FOLDER_ENCRYPTED.into(),
            name: "D".into(),
            config: serde_json::json!({"path": "/tmp/x", "recipient": keys.recipient()}),
            cloud: false,
            enabled: true,
            created_at: 0,
            last_ok: None,
            last_error: None,
            last_error_at: None,
            failures: 0,
            remaining: None,
            pending_deletes: 0,
            catalog_mark: None,
            checked_at: None,
        };
        assert_eq!(crate::engine::error_code(&open(&d, &s).err().unwrap()), "secret_missing");
        s.set("d", SecretKind::Keys, &keys.local_secret()).unwrap();
        let (_, l) = open(&d, &s).unwrap();
        assert!(l.encrypted());
        // La raggiungibilità di una cartella non chiede segreti.
        s.delete("d", SecretKind::Keys).unwrap();
        assert!(remote(&d, &s).is_ok());
        // S3: per il controllo e il ripristino basta il segreto S3, anche
        // senza la chiave locale (persa con il portachiavi).
        let s3 = Destination {
            kind: S3.into(),
            config: serde_json::json!({
                "s3": {"endpoint": "https://s3.example.com", "region": "us-east-1", "bucket": "b",
                       "prefix": "p", "path_style": true, "access_key": "k", "allow_http": false},
                "recipient": keys.recipient(),
            }),
            ..d
        };
        assert_eq!(crate::engine::error_code(&remote(&s3, &s).err().unwrap()), "secret_missing");
        s.set("d", SecretKind::S3, &pw("segreto")).unwrap();
        assert!(remote(&s3, &s).is_ok());
        assert_eq!(crate::engine::error_code(&open(&s3, &s).err().unwrap()), "secret_missing");
    }
}
