//! Integrazione con editor RAW esistenti (darktable, RawTherapee) per l'editing
//! avanzato. L'originale nella libreria non viene mai toccato: l'editor lavora
//! su una copia in `<libreria>/cache/edit/<id>/<nome originale>`, accanto alla
//! quale salva il proprio file di modifiche (.xmp / .pp3).

use photocore::store::Codec;
use photocore::Library;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Serialize, Clone)]
pub struct Editor {
    pub id: String,
    pub name: String,
    pub path: String,
}

fn which(bin: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths).map(|d| d.join(bin)).find(|p| p.is_file())
}

fn candidates() -> Vec<(&'static str, &'static str, Vec<PathBuf>)> {
    let mut v = vec![];
    if cfg!(target_os = "macos") {
        v.push(("darktable", "darktable", vec![PathBuf::from("/Applications/darktable.app")]));
        v.push(("rawtherapee", "RawTherapee", vec![PathBuf::from("/Applications/RawTherapee.app")]));
    } else if cfg!(target_os = "windows") {
        let pf = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        v.push(("darktable", "darktable", vec![pf.join(r"darktable\bin\darktable.exe")]));
        // RawTherapee si installa in una cartella con la versione nel nome.
        let rt: Vec<PathBuf> = std::fs::read_dir(pf.join("RawTherapee"))
            .map(|it| it.filter_map(|e| e.ok()).map(|e| e.path().join("rawtherapee.exe")).collect())
            .unwrap_or_default();
        v.push(("rawtherapee", "RawTherapee", rt));
    } else {
        v.push(("darktable", "darktable", which("darktable").into_iter().collect()));
        v.push(("rawtherapee", "RawTherapee", which("rawtherapee").into_iter().collect()));
    }
    v
}

pub fn detect() -> Vec<Editor> {
    candidates()
        .into_iter()
        .filter_map(|(id, name, paths)| {
            paths.into_iter().find(|p| p.exists()).map(|p| Editor { id: id.into(), name: name.into(), path: p.display().to_string() })
        })
        .collect()
}

fn working_copy(lib: &Library, id: i64) -> anyhow::Result<PathBuf> {
    let a = lib.asset(id)?;
    let dir = lib.root.join("cache/edit").join(id.to_string());
    std::fs::create_dir_all(&dir)?;
    let name = Path::new(&a.filename).file_name().map(|n| n.to_owned()).unwrap_or_else(|| format!("{id}.{}", a.ext).into());
    let dest = dir.join(name);
    if !dest.exists() {
        // Copia atomica e verificata: un'interruzione non lascia un file troncato.
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        let h = {
            let mut w = std::io::BufWriter::new(tmp.as_file_mut());
            let h = lib.store.copy_to(&a.hash, Codec::parse(&a.codec)?, &mut w)?;
            // Lo svuotamento del buffer può fallire (es. disco pieno): va controllato.
            std::io::Write::flush(&mut w)?;
            h
        };
        if h != a.hash {
            anyhow::bail!("copia di lavoro non corrispondente all'originale");
        }
        tmp.as_file().sync_all()?;
        tmp.persist(&dest)?;
    }
    Ok(dest)
}

pub fn open(lib: &Library, id: i64, editor: &str) -> anyhow::Result<()> {
    let ed = detect()
        .into_iter()
        .find(|e| e.id == editor)
        .ok_or_else(|| anyhow::anyhow!("{editor} non è installato"))?;
    let file = working_copy(lib, id)?;
    if cfg!(target_os = "macos") {
        Command::new("open").arg("-a").arg(&ed.path).arg(&file).spawn()?;
    } else {
        Command::new(&ed.path).arg(&file).spawn()?;
    }
    Ok(())
}
