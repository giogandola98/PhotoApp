//! Backup secrets in the system keychain (macOS Keychain, Windows Credential
//! Manager, Secret Service on Linux). Never on file and never sent to the UI:
//! commands receive and store them; reads serve backup runs, restore and the
//! S3 bucket check.

use photobackup::connect::{SecretKind, Secrets};
use photobackup::secrecy::{ExposeSecret, SecretString};
use photocore::tr;

/// Service of the keychain entries (one per destination and secret).
const SERVICE: &str = "io.github.giogandola98.photoapp.backup";

pub struct Keychain;

fn entry(dest: &str, kind: SecretKind) -> anyhow::Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, &kind.account(dest)).map_err(unavailable)
}

/// Keychain error without details that could contain the secret.
fn unavailable(e: keyring::Error) -> anyhow::Error {
    let kind = match &e {
        keyring::Error::NoStorageAccess(_) => "access denied",
        keyring::Error::PlatformFailure(_) => "system error",
        _ => "error",
    };
    log::warn!("keychain: {kind}");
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
        // Read back: on Linux without a running Secret Service, saving can
        // "succeed" without the secret being kept.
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
