//! CLI di servizio: `photobackup <libreria.photoapp> <cartella> [--take-over] [--restart] [--confirm-deletes]`
//! Esegue un giro di copia di sicurezza su cartella verso
//! `<cartella>/<Nome>.photoapp` (aggiunge la destinazione se manca, con il
//! percorso intero come nome, mentre l'app usa il nome della cartella).
use photobackup::{engine::Outcome, FsRemote, Options, State};
use photocore::Library;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

fn main() -> anyhow::Result<()> {
    photocore::logging::init();
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!(
            "uso: photobackup <libreria.photoapp> <cartella> [--take-over] [--restart] [--confirm-deletes]"
        );
        std::process::exit(2);
    }
    let opts = Options {
        take_over: args.iter().any(|a| a == "--take-over"),
        restart: args.iter().any(|a| a == "--restart"),
        confirm_deletes: args.iter().any(|a| a == "--confirm-deletes"),
    };
    let lib = Library::open(PathBuf::from(&args[1]))?;
    // Stessi controlli dell'app: mai dentro la libreria, mai sopra di essa.
    let library_id = lib.reader().library_id()?;
    let dir = photobackup::location::mirror_dir(&PathBuf::from(&args[2]), &lib.root, &library_id)?;
    let parent = dir.parent().map(PathBuf::from).unwrap_or_default();
    let state = State::open(&lib.root)?;
    let cfg = photobackup::location::folder_config(&dir)?;
    let dest = match state.destinations()?.into_iter().find(|d| d.config == cfg) {
        Some(d) => d,
        None => state.add_destination(
            "folder",
            &parent.display().to_string(),
            &cfg,
            photobackup::cloud::looks_cloud_synced(&parent),
        )?,
    };
    let remote = FsRemote::new(&dir);
    let cancel = AtomicBool::new(false);
    let out = photobackup::run(&lib, &state, &dest, &remote, opts, &cancel, &mut |p| {
        eprint!(
            "\r{:?} {}/{}  {} byte   ",
            p.phase, p.done, p.total, p.bytes
        )
    })?;
    eprintln!();
    match out {
        Outcome::Complete(r) => println!(
            "copiati {}  byte {}  rovinati {}  da copiare {}  non copiati {}  eliminati {}  eliminazioni sospese {}",
            r.uploaded,
            r.bytes,
            r.damaged.len(),
            r.remaining,
            r.failed,
            r.deleted,
            r.held_deletes
        ),
        Outcome::Cancelled(_) => println!("interrotta"),
        Outcome::NeedsTakeOver { updated_at } => {
            println!("un'altra installazione scrive qui (ultimo giro {updated_at}): usa --take-over")
        }
    }
    Ok(())
}
