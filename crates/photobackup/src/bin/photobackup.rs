//! Service CLI: `photobackup <library.photoapp> <folder> [--take-over] [--restart] [--confirm-deletes]`
//! Runs one folder backup round into `<folder>/<Name>.photoapp` (adds the
//! destination if missing, named after the full path, whereas the app uses
//! the folder name).
use photobackup::{engine::Outcome, FsRemote, Options, State};
use photocore::Library;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

fn main() -> anyhow::Result<()> {
    photocore::logging::init();
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!(
            "usage: photobackup <library.photoapp> <folder> [--take-over] [--restart] [--confirm-deletes]"
        );
        std::process::exit(2);
    }
    let opts = Options {
        take_over: args.iter().any(|a| a == "--take-over"),
        restart: args.iter().any(|a| a == "--restart"),
        confirm_deletes: args.iter().any(|a| a == "--confirm-deletes"),
    };
    let lib = Library::open(PathBuf::from(&args[1]))?;
    // Same checks as the app: never inside the library, never above it.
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
            "uploaded {}  bytes {}  damaged {}  remaining {}  failed {}  deleted {}  held deletes {}",
            r.uploaded,
            r.bytes,
            r.damaged.len(),
            r.remaining,
            r.failed,
            r.deleted,
            r.held_deletes
        ),
        Outcome::Cancelled(_) => println!("cancelled"),
        Outcome::NeedsTakeOver { updated_at } => {
            println!("another installation writes here (last round {updated_at}): use --take-over")
        }
    }
    Ok(())
}
