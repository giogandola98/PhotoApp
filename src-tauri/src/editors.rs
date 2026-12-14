//! Integration with existing RAW editors (darktable, RawTherapee) for advanced
//! editing. The original in the library is never touched: the editor works on
//! a copy in `<library>/edits/<id>/<original name>`, next to which it saves
//! its own edit file (.xmp / .pp3).

use photocore::tr;
use photocore::Library;
use serde::Serialize;
use std::path::PathBuf;
use std::process::Command;

#[derive(Serialize, Clone)]
pub struct Editor {
    pub id: String,
    pub name: String,
    pub path: String,
}

fn which(bin: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

fn candidates() -> Vec<(&'static str, &'static str, Vec<PathBuf>)> {
    let mut v = vec![];
    if cfg!(target_os = "macos") {
        v.push((
            "darktable",
            "darktable",
            vec![PathBuf::from("/Applications/darktable.app")],
        ));
        v.push((
            "rawtherapee",
            "RawTherapee",
            vec![PathBuf::from("/Applications/RawTherapee.app")],
        ));
    } else if cfg!(target_os = "windows") {
        let pf = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        v.push((
            "darktable",
            "darktable",
            vec![pf.join(r"darktable\bin\darktable.exe")],
        ));
        // RawTherapee installs into a folder with the version in its name.
        let rt: Vec<PathBuf> = std::fs::read_dir(pf.join("RawTherapee"))
            .map(|it| {
                it.filter_map(|e| e.ok())
                    .map(|e| e.path().join("rawtherapee.exe"))
                    .collect()
            })
            .unwrap_or_default();
        v.push(("rawtherapee", "RawTherapee", rt));
    } else {
        v.push((
            "darktable",
            "darktable",
            which("darktable").into_iter().collect(),
        ));
        v.push((
            "rawtherapee",
            "RawTherapee",
            which("rawtherapee").into_iter().collect(),
        ));
    }
    v
}

pub fn detect() -> Vec<Editor> {
    candidates()
        .into_iter()
        .filter_map(|(id, name, paths)| {
            paths.into_iter().find(|p| p.exists()).map(|p| Editor {
                id: id.into(),
                name: name.into(),
                path: p.display().to_string(),
            })
        })
        .collect()
}

pub fn open(lib: &Library, id: i64, editor: &str) -> anyhow::Result<()> {
    let ed = detect()
        .into_iter()
        .find(|e| e.id == editor)
        .ok_or_else(|| anyhow::anyhow!(tr!(EditorNotInstalled, editor = editor)))?;
    // Working copy in the library (cloned, verified, expires when no longer used).
    let file = lib.edit_copy(id)?;
    if cfg!(target_os = "macos") {
        Command::new("open")
            .arg("-a")
            .arg(&ed.path)
            .arg(&file)
            .spawn()?;
    } else {
        Command::new(&ed.path).arg(&file).spawn()?;
    }
    Ok(())
}
