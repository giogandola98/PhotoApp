//! CLI di servizio: `photoctl <libreria> import <cartella> | apple [libreria.photoslibrary] | stats | verify`
use photocore::{applephotos, import, Library};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("uso: photoctl <libreria.photoapp> import <cartella> | apple [path] | export <cartella> | stats | verify");
        std::process::exit(2);
    }
    let lib = Library::open(PathBuf::from(&args[1]))?;
    let cancel = AtomicBool::new(false);
    let t = std::time::Instant::now();
    let mut show = |p: &import::Progress| {
        eprint!("\r{:<28} {}/{}  nuovi {}  duplicati {}  errori {}   ", p.phase, p.done, p.total, p.imported, p.duplicates, p.failed);
    };
    match args[2].as_str() {
        "import" => {
            let p = import::import_folder(&lib, &PathBuf::from(&args[3]), &cancel, &mut show)?;
            eprintln!();
            for e in &p.errors { eprintln!("  ! {e}"); }
        }
        "apple" => {
            let src = args.get(3).map(PathBuf::from).or_else(applephotos::default_library).expect("libreria Apple Foto non trovata");
            let r = applephotos::import_apple_photos(&lib, &src, &cancel, &mut show)?;
            eprintln!();
            println!("album {}  live {}  modificate {}  originali mancanti {}", r.albums, r.live_photos, r.edited, r.missing_originals);
            for e in &r.progress.errors { eprintln!("  ! {e}"); }
        }
        "export" => {
            let ids: Vec<i64> = { let db = lib.db(); let mut st = db.conn.prepare("SELECT id FROM assets")?; let v = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?; v };
            let n = lib.export(&ids, &PathBuf::from(&args[3]))?;
            println!("esportati {n}");
        }
        "verify" => {
            let bad = lib.verify_all()?;
            println!("blob corrotti: {}", bad.len());
            for b in bad { println!("  {b}"); }
        }
        _ => {}
    }
    let s = lib.db().stats()?;
    println!(
        "elementi {} (foto {}, video {}, raw {}, geotag {})  originali {:.1} MB → su disco {:.1} MB ({:.1}%)  [{:.1}s]",
        s.assets, s.photos, s.videos, s.raws, s.geotagged,
        s.orig_bytes as f64 / 1e6, s.stored_bytes as f64 / 1e6,
        if s.orig_bytes > 0 { 100.0 * (1.0 - s.stored_bytes as f64 / s.orig_bytes as f64) } else { 0.0 },
        t.elapsed().as_secs_f64()
    );
    Ok(())
}
