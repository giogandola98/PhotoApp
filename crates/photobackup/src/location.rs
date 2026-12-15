//! Where a library's backup goes inside a folder chosen by the user:
//! checks shared by the app and the `photobackup` command.

use anyhow::{Context, Result};
use photocore::tr;
use std::path::{Path, PathBuf};

/// Strips the `\\?\` prefix that `canonicalize` adds on Windows: the path
/// is saved and shown the way the user knows it.
pub fn plain_path(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

/// Backup folder for the library `lib_root` inside `parent`:
/// `<Library name>.photoapp`, or this library's backup already there, or a
/// free name. Never inside the library, nor a folder that contains the
/// library itself.
pub fn mirror_dir(parent: &Path, lib_root: &Path, library_id: &str) -> Result<PathBuf> {
    pick_dir(parent, lib_root, library_id, "photoapp", true)
}

/// Like [`mirror_dir`], for an encrypted backup (repository format, not
/// openable as a library): `<Library name>.photoapp-encrypted`.
pub fn repository_dir(parent: &Path, lib_root: &Path, library_id: &str) -> Result<PathBuf> {
    pick_dir(parent, lib_root, library_id, "photoapp-encrypted", false)
}

fn pick_dir(
    parent: &Path,
    lib_root: &Path,
    library_id: &str,
    ext: &str,
    mirror: bool,
) -> Result<PathBuf> {
    let parent = std::fs::canonicalize(parent)?;
    anyhow::ensure!(parent.is_dir(), tr!(BackupNotAFolder));
    let root = std::fs::canonicalize(lib_root)?;
    // Inside the library the backup would end up in the backup.
    anyhow::ensure!(!parent.starts_with(&root), tr!(BackupInsideLibrary));
    let stem = root
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "PhotoApp".into());
    for i in 1..=20 {
        let name = if i == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem} ({i}).{ext}")
        };
        let dir = parent.join(name);
        // Never the library itself (chosen folder = the one containing it).
        if dir == root || root.starts_with(&dir) {
            continue;
        }
        if !dir.exists() {
            return Ok(plain_path(dir));
        }
        // A detached backup (opened as a library) is not picked again, even
        // if its old marker, not renamed, still names this library.
        // If it cannot be told, it is treated as detached.
        if mirror {
            let detached = photocore::library::BACKUP_MARKERS_DETACHED.iter().any(|m| {
                !matches!(
                    std::fs::symlink_metadata(dir.join(m)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                )
            });
            if !detached && marker_library_id(&dir).as_deref() == Some(library_id) {
                return Ok(plain_path(dir));
            }
        } else if json_library_id(&dir.join(crate::layout::REPOSITORY)).as_deref()
            == Some(library_id)
        {
            return Ok(plain_path(dir));
        }
    }
    anyhow::bail!(tr!(BackupNoName))
}

/// Library id in a backup's marker, if any.
fn marker_library_id(dir: &Path) -> Option<String> {
    json_library_id(&dir.join(crate::engine::MARKER))
}

/// `library_id` of a small JSON file (marker, description).
fn json_library_id(p: &Path) -> Option<String> {
    use std::io::Read;
    // From an untrusted folder read little, and only a regular file (not a
    // link to a device or a pipe, which would block).
    if !std::fs::symlink_metadata(p).ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    std::fs::File::open(p)
        .ok()?
        .take(64 * 1024 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > 64 * 1024 {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&buf).ok()?;
    v.get("library_id")?.as_str().map(str::to_string)
}

/// Configuration of a `folder` destination (see `Destination::folder`).
pub fn folder_config(dir: &Path) -> Result<serde_json::Value> {
    let s = dir
        .to_str()
        .with_context(|| format!("invalid path: {}", dir.display()))?;
    Ok(serde_json::json!({ "path": s }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_is_read_only_from_a_small_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(crate::engine::MARKER);
        assert_eq!(marker_library_id(dir.path()), None);
        std::fs::write(&p, br#"{"library_id":"abc"}"#).unwrap();
        assert_eq!(marker_library_id(dir.path()).as_deref(), Some("abc"));
        std::fs::write(&p, vec![b' '; 70 * 1024]).unwrap();
        assert_eq!(marker_library_id(dir.path()), None);
        #[cfg(unix)]
        {
            let other = dir.path().join("other.json");
            std::fs::write(&other, br#"{"library_id":"abc"}"#).unwrap();
            std::fs::remove_file(&p).unwrap();
            std::os::unix::fs::symlink(&other, &p).unwrap();
            assert_eq!(marker_library_id(dir.path()), None);
        }
    }

    #[test]
    fn the_copy_never_goes_inside_or_onto_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("Photos.photoapp");
        std::fs::create_dir_all(lib.join("originals")).unwrap();
        // Inside the library: no.
        assert!(mirror_dir(&lib.join("originals"), &lib, "x").is_err());
        // In the folder containing the library: another name, never the
        // library itself.
        let d = mirror_dir(dir.path(), &lib, "x").unwrap();
        assert_eq!(d.file_name().unwrap(), "Photos (2).photoapp");
    }

    #[test]
    fn a_detached_copy_is_not_picked_again() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib/Photos.photoapp");
        std::fs::create_dir_all(&lib).unwrap();
        let dest = dir.path().join("disk");
        let copy = dest.join("Photos.photoapp");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join(crate::engine::MARKER), br#"{"library_id":"x"}"#).unwrap();
        assert_eq!(
            mirror_dir(&dest, &lib, "x").unwrap().file_name().unwrap(),
            "Photos.photoapp"
        );
        // Detached, with the old, not renamed marker next to it: with the
        // current name and with the one written up to 0.1.9.
        for detached in photocore::library::BACKUP_MARKERS_DETACHED {
            std::fs::write(copy.join(detached), b"{}").unwrap();
            assert_eq!(
                mirror_dir(&dest, &lib, "x").unwrap().file_name().unwrap(),
                "Photos (2).photoapp",
                "{detached}"
            );
            std::fs::remove_file(copy.join(detached)).unwrap();
        }
    }
}
