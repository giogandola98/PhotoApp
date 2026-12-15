//! Cloud-synced folders (OneDrive, Dropbox, iCloud Drive, Google Drive…).
//! There a freshly written file gets uploaded and may then be evicted from
//! the disk ("online only"): reading it back later would download it all
//! again. In cloud mode the backup reads each file back only once, right
//! after writing it, and from then on trusts its size.

use std::path::Path;

/// Folder names typical of sync clients.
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

/// Does the folder look synced by a cloud service? Judged from the path and,
/// where the system tells, from the "online only" file attributes.
/// The user can always correct it by hand.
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
        // OneDrive roots from the environment variables (Windows ones:
        // elsewhere they are missing and the check finds nothing).
        ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
            .iter()
            .filter_map(std::env::var_os)
            .any(|root| !root.is_empty() && path.starts_with(Path::new(&root)))
    }
}

#[cfg(target_os = "macos")]
fn by_attributes(path: &Path) -> bool {
    use std::os::macos::fs::MetadataExt;
    // SF_DATALESS: file or folder whose data lives only in the cloud
    // (File Provider: iCloud Drive, recent OneDrive and Dropbox).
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
