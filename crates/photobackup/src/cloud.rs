//! Cartelle sincronizzate dal cloud (OneDrive, Dropbox, iCloud Drive,
//! Google Drive…). Lì un file appena scritto viene caricato e poi può essere
//! tolto dal disco ("solo online"): rileggerlo più tardi lo riscaricherebbe
//! tutto. In modalità cloud la copia rilegge ogni file una volta sola, subito
//! dopo averlo scritto, e poi si fida della dimensione.

use std::path::Path;

/// Nomi di cartelle tipici dei client di sincronizzazione.
const CLOUD_NAMES: &[&str] = &[
    "onedrive",
    "dropbox",
    "icloud drive",
    "icloud~",
    "mobile documents",
    "cloudstorage",
    "google drive",
    "googledrive",
    "my drive",
    "pcloud",
    "mega",
    "nextcloud",
    "owncloud",
    "box sync",
    "sync.com",
];

/// La cartella sembra sincronizzata da un servizio cloud? Dal percorso e,
/// dove il sistema lo dice, dagli attributi dei file "solo online".
/// L'utente può sempre correggere a mano.
pub fn looks_cloud_synced(path: &Path) -> bool {
    by_name(path) || by_attributes(path)
}

fn by_name(path: &Path) -> bool {
    path.components().any(|c| {
        let n = c.as_os_str().to_string_lossy().to_lowercase();
        CLOUD_NAMES
            .iter()
            .any(|k| n == *k || n.starts_with(&format!("{k} -")) || n.starts_with(&format!("{k}-")))
    }) || {
        // Radici di OneDrive dalle variabili d'ambiente (di Windows: altrove
        // mancano e il controllo non trova niente).
        ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
            .iter()
            .filter_map(std::env::var_os)
            .any(|root| !root.is_empty() && path.starts_with(Path::new(&root)))
    }
}

#[cfg(target_os = "macos")]
fn by_attributes(path: &Path) -> bool {
    use std::os::macos::fs::MetadataExt;
    // SF_DATALESS: file o cartella i cui dati stanno solo nel cloud
    // (File Provider: iCloud Drive, OneDrive, Dropbox recenti).
    const SF_DATALESS: u32 = 0x4000_0000;
    path.ancestors()
        .filter_map(|p| std::fs::metadata(p).ok())
        .any(|m| m.st_flags() & SF_DATALESS != 0)
}

#[cfg(windows)]
fn by_attributes(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
    const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x40000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    const FILE_ATTRIBUTE_PINNED: u32 = 0x0008_0000;
    const FILE_ATTRIBUTE_UNPINNED: u32 = 0x0010_0000;
    let mask = FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        | FILE_ATTRIBUTE_PINNED
        | FILE_ATTRIBUTE_UNPINNED;
    path.ancestors()
        .filter_map(|p| std::fs::metadata(p).ok())
        .any(|m| m.file_attributes() & mask != 0)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn by_attributes(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_sync_folders_are_recognized() {
        for p in [
            "/Users/a/Library/CloudStorage/OneDrive-Personale/Foto",
            "/Users/a/Library/Mobile Documents/com~apple~CloudDocs/Copia",
            "/home/a/Dropbox/Copia",
            "/Users/a/OneDrive - Azienda/Copia",
            "/home/a/Nextcloud/Foto",
        ] {
            assert!(by_name(Path::new(p)), "{p}");
        }
        for p in [
            "/Volumes/Disco esterno/Copie",
            "/mnt/nas/foto",
            "/home/a/Megafoto",
        ] {
            assert!(!by_name(Path::new(p)), "{p}");
        }
    }
}
