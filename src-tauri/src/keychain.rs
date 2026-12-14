//! Segreti della copia di sicurezza nel portachiavi del sistema (Portachiavi
//! di macOS, Gestione credenziali di Windows, Secret Service su Linux). Mai
//! su file e mai verso l'interfaccia: i comandi li ricevono e li salvano, le
//! letture servono ai giri, al ripristino e al controllo del bucket S3.

use photobackup::connect::{SecretKind, Secrets};
use photobackup::secrecy::{ExposeSecret, SecretString};
use photocore::tr;

/// Servizio delle voci nel portachiavi (una per destinazione e segreto).
const SERVICE: &str = "io.github.giogandola98.photoapp.backup";

pub struct Keychain;

fn entry(dest: &str, kind: SecretKind) -> anyhow::Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, &kind.account(dest)).map_err(unavailable)
}

/// Errore del portachiavi senza dettagli che potrebbero contenere il segreto.
fn unavailable(e: keyring::Error) -> anyhow::Error {
    let kind = match &e {
        keyring::Error::NoStorageAccess(_) => "accesso negato",
        keyring::Error::PlatformFailure(_) => "errore del sistema",
        _ => "errore",
    };
    log::warn!("portachiavi: {kind}");
    anyhow::anyhow!(tr!(BackupKeychainUnavailable))
}

impl Secrets for Keychain {
    fn get(&self, dest: &str, kind: SecretKind) -> anyhow::Result<Option<SecretString>> {
        match entry(dest, kind)?.get_password() {
            Ok(s) => Ok(Some(SecretString::from(s))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(unavailable(e)),
        }
    }

    fn set(&self, dest: &str, kind: SecretKind, value: &SecretString) -> anyhow::Result<()> {
        entry(dest, kind)?
            .set_password(value.expose_secret())
            .map_err(unavailable)?;
        // Riletto: su Linux senza Secret Service attivo il salvataggio può
        // "riuscire" senza che il segreto resti.
        match self.get(dest, kind)? {
            Some(back) if back.expose_secret() == value.expose_secret() => Ok(()),
            _ => anyhow::bail!(tr!(BackupKeychainUnavailable)),
        }
    }

    fn delete(&self, dest: &str, kind: SecretKind) -> anyhow::Result<()> {
        match entry(dest, kind)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(unavailable(e)),
        }
    }
}
