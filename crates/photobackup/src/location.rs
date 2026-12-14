//! Dove va la copia di una libreria dentro una cartella scelta dall'utente:
//! controlli comuni all'app e al comando `photobackup`.

use anyhow::{Context, Result};
use photocore::tr;
use std::path::{Path, PathBuf};

/// Toglie il prefisso `\\?\` che `canonicalize` aggiunge su Windows: il
/// percorso si salva e si mostra come lo conosce l'utente.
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

/// Cartella della copia per la libreria `lib_root` dentro `parent`:
/// `<Nome della libreria>.photoapp`, oppure la copia di questa libreria già
/// presente lì, oppure un nome libero. Mai dentro la libreria, né una
/// cartella che contiene la libreria stessa.
pub fn mirror_dir(parent: &Path, lib_root: &Path, library_id: &str) -> Result<PathBuf> {
    pick_dir(parent, lib_root, library_id, "photoapp", true)
}

/// Come [`mirror_dir`], per una copia cifrata (formato repository, non
/// apribile come libreria): `<Nome della libreria>.photoapp-encrypted`.
pub fn repository_dir(parent: &Path, lib_root: &Path, library_id: &str) -> Result<PathBuf> {
    pick_dir(parent, lib_root, library_id, "photoapp-encrypted", false)
}

fn pick_dir(parent: &Path, lib_root: &Path, library_id: &str, ext: &str, mirror: bool) -> Result<PathBuf> {
    let parent = std::fs::canonicalize(parent)?;
    anyhow::ensure!(parent.is_dir(), tr!(BackupNotAFolder));
    let root = std::fs::canonicalize(lib_root)?;
    // Dentro la libreria la copia finirebbe nella copia.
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
        // Mai la libreria stessa (cartella scelta = quella che la contiene).
        if dir == root || root.starts_with(&dir) {
            continue;
        }
        if !dir.exists() {
            return Ok(plain_path(dir));
        }
        // Una copia staccata (aperta come libreria) non si riprende, anche
        // se il suo marcatore vecchio, non rinominato, cita ancora questa
        // libreria.
        // Se non si riesce a sapere, la si tratta come staccata.
        if mirror {
            let detached = !matches!(
                std::fs::symlink_metadata(dir.join(photocore::library::BACKUP_MARKER_DETACHED)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            );
            if !detached && marker_library_id(&dir).as_deref() == Some(library_id) {
                return Ok(plain_path(dir));
            }
        } else if json_library_id(&dir.join(crate::layout::REPOSITORY)).as_deref() == Some(library_id) {
            return Ok(plain_path(dir));
        }
    }
    anyhow::bail!(tr!(BackupNoName))
}

/// Identificativo della libreria nel marcatore di una copia, se c'è.
fn marker_library_id(dir: &Path) -> Option<String> {
    json_library_id(&dir.join(crate::engine::MARKER))
}

/// `library_id` di un file JSON piccolo (marcatore, descrizione).
fn json_library_id(p: &Path) -> Option<String> {
    use std::io::Read;
    // Da una cartella non fidata si legge poco, e solo un file normale (non
    // un collegamento a un dispositivo o una pipe, che bloccherebbero).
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

/// Configurazione di una destinazione `folder` (vedi `Destination::folder`).
pub fn folder_config(dir: &Path) -> Result<serde_json::Value> {
    let s = dir
        .to_str()
        .with_context(|| format!("percorso non valido: {}", dir.display()))?;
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
            let other = dir.path().join("altro.json");
            std::fs::write(&other, br#"{"library_id":"abc"}"#).unwrap();
            std::fs::remove_file(&p).unwrap();
            std::os::unix::fs::symlink(&other, &p).unwrap();
            assert_eq!(marker_library_id(dir.path()), None);
        }
    }

    #[test]
    fn the_copy_never_goes_inside_or_onto_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("Foto.photoapp");
        std::fs::create_dir_all(lib.join("originals")).unwrap();
        // Dentro la libreria: no.
        assert!(mirror_dir(&lib.join("originals"), &lib, "x").is_err());
        // Nella cartella che contiene la libreria: un altro nome, mai la
        // libreria stessa.
        let d = mirror_dir(dir.path(), &lib, "x").unwrap();
        assert_eq!(d.file_name().unwrap(), "Foto (2).photoapp");
    }

    #[test]
    fn a_detached_copy_is_not_picked_again() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib/Foto.photoapp");
        std::fs::create_dir_all(&lib).unwrap();
        let dest = dir.path().join("disco");
        let copy = dest.join("Foto.photoapp");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join(crate::engine::MARKER), br#"{"library_id":"x"}"#).unwrap();
        assert_eq!(mirror_dir(&dest, &lib, "x").unwrap().file_name().unwrap(), "Foto.photoapp");
        // Staccata, con il marcatore vecchio non rinominato accanto.
        std::fs::write(copy.join(photocore::library::BACKUP_MARKER_DETACHED), b"{}").unwrap();
        assert_eq!(
            mirror_dir(&dest, &lib, "x").unwrap().file_name().unwrap(),
            "Foto (2).photoapp"
        );
    }
}
