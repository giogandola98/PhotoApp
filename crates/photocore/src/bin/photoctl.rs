//! CLI di servizio: `photoctl <libreria> import <cartella> | apple [libreria.photoslibrary] | export <cartella> | stats | verify`
use photocore::{applephotos, export, import, Library};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

fn main() -> anyhow::Result<()> {
    photocore::logging::init();
    let args: Vec<String> = std::env::args().collect();
    let usage = || -> ! {
        eprintln!("uso: photoctl <libreria.photoapp> import <cartella> | apple [path] | export <cartella> | stats | verify");
        std::process::exit(2)
    };
    if args.len() < 3 {
        usage();
    }
    let arg3 = || args.get(3).map(PathBuf::from).unwrap_or_else(|| usage());
    let lib = Library::open(PathBuf::from(&args[1]))?;
    let cancel = AtomicBool::new(false);
    let t = std::time::Instant::now();
    let mut show = |p: &import::Progress| {
        eprint!(
            "\r{:<28} {}/{}  nuovi {}  duplicati {}  dal cestino {}  errori {}   ",
            p.phase, p.done, p.total, p.imported, p.duplicates, p.restored, p.failed
        );
    };
    match args[2].as_str() {
        "import" => {
            let p = import::import_folder(&lib, &arg3(), &cancel, &mut show)?;
            eprintln!();
            for e in &p.errors {
                eprintln!("  ! {e}");
            }
        }
        "apple" => {
            let src = args
                .get(3)
                .map(PathBuf::from)
                .or_else(applephotos::default_library)
                .ok_or_else(|| anyhow::anyhow!("libreria Apple Foto non trovata"))?;
            let r = applephotos::import_apple_photos(&lib, &src, &cancel, &mut show)?;
            eprintln!();
            println!(
                "album {}  live {}  modificate {}  originali mancanti {}",
                r.albums, r.live_photos, r.edited, r.missing_originals
            );
            for e in &r.progress.errors {
                eprintln!("  ! {e}");
            }
        }
        "export" => {
            // Tutta la libreria, originali identici (cartelle anno/mese, XMP).
            let p = export::export_library(&lib, &arg3(), true, &cancel, &mut |p| {
                eprint!("\resportati {}/{}   ", p.done, p.total)
            })?;
            eprintln!();
            // `errors` tiene solo i primi: il conto vero è `failed`.
            println!(
                "esportati {}  errori {}",
                p.done.saturating_sub(p.failed),
                p.failed
            );
            for e in &p.errors {
                eprintln!("  ! {e}");
            }
        }
        "verify" => {
            let r = lib.verify_originals(&cancel, &|_, _| {})?;
            println!(
                "blob corrotti: {}  illeggibili: {}",
                r.corrupt.len(),
                r.unreadable.len()
            );
            {
                let db = lib.reader();
                for b in &r.corrupt {
                    println!("  {b}  {}", db.name_for_hash(b)?);
                }
                for (b, e) in &r.unreadable {
                    println!("  {b}  {}: {e}", db.name_for_hash(b)?);
                }
            }
            // Il registro l'ha già scritto la verifica.
            match (&r.log_file, &r.log_error) {
                (Some(p), _) => println!("registro: {}", p.display()),
                (None, Some(e)) => eprintln!("registro non scritto: {e}"),
                (None, None) => {}
            }
        }
        "stats" => {}
        _ => usage(),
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
