//! Times a backup round on a synthetic library:
//! `cargo run --release -p photobackup --example bench -- <work folder> [originals] [bytes]`
//! Creates `<folder>/Bench.photoapp` with random originals (raw codec) and
//! backs up into `<folder>/Disco`. First round full, second with no changes,
//! third with one new original. Delete the folder by hand afterwards.
use photobackup::{FsRemote, Options, State};
use photocore::Library;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn add_blobs(lib: &Library, from: usize, n: usize, size: usize) -> anyhow::Result<()> {
    let db = lib.db();
    db.execute_raw("BEGIN")?;
    for i in from..from + n {
        let mut data = vec![0u8; size];
        // Different content for each original (truly incompressible data is
        // not needed: the codec is raw).
        for (k, b) in data.iter_mut().enumerate() {
            *b = ((i * 2654435761 + k * 40503) >> 7) as u8;
        }
        let hash = blake3::hash(&data).to_hex().to_string();
        let p = lib.store.path_for(&hash);
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(&p, &data)?;
        db.execute_raw(&format!(
            "INSERT INTO blobs VALUES ('{hash}','raw',{size},{size})"
        ))?;
        db.execute_raw(&format!(
            "INSERT INTO assets(hash,kind,filename,ext,taken_at,imported_at) VALUES ('{hash}','image','f{i}.jpg','jpg',{i},0)"
        ))?;
    }
    db.execute_raw("COMMIT")?;
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let work = PathBuf::from(args.get(1).expect("work folder"));
    let n: usize = args.get(2).map(|s| s.parse().unwrap()).unwrap_or(20_000);
    let size: usize = args.get(3).map(|s| s.parse().unwrap()).unwrap_or(4096);
    let disk = work.join("Disco");
    std::fs::create_dir_all(&disk)?;
    let lib = Library::open(work.join("Bench.photoapp"))?;
    let t = Instant::now();
    add_blobs(&lib, 0, n, size)?;
    println!(
        "synthetic library: {n} originals of {size} bytes in {:.1?}",
        t.elapsed()
    );
    let state = State::open(&lib.root)?;
    let cfg = serde_json::json!({ "path": disk.join("Bench.photoapp") });
    let dest = state.add_destination("folder", "Disco", &cfg, false)?;
    let remote = FsRemote::new(disk.join("Bench.photoapp"));
    let cancel = AtomicBool::new(false);
    let go = |label: &str| -> anyhow::Result<()> {
        let t = Instant::now();
        let mut phases: Vec<(String, Instant)> = vec![];
        let out = photobackup::run(
            &lib,
            &state,
            &dest,
            &remote,
            Options::default(),
            &cancel,
            &mut |p| {
                let ph = format!("{:?}", p.phase);
                if phases.last().map(|(x, _)| x != &ph).unwrap_or(true) {
                    phases.push((ph, Instant::now()));
                }
            },
        )?;
        let total = t.elapsed();
        let mut line = String::new();
        for (i, (ph, at)) in phases.iter().enumerate() {
            let end = phases.get(i + 1).map(|x| x.1).unwrap_or_else(Instant::now);
            line.push_str(&format!("{ph} {:.2?}  ", end - *at));
        }
        let rep = match out {
            photobackup::Outcome::Complete(r) => {
                format!("uploaded {} adopted {}", r.uploaded, r.adopted)
            }
            o => format!("{o:?}"),
        };
        println!("{label}: {total:.2?}  ({rep})  {line}");
        Ok(())
    };
    go("first round")?;
    go("second round, no changes")?;
    add_blobs(&lib, n, 1, size)?;
    go("third round, 1 new original")?;
    state.forget_all(&dest.id)?;
    go("state lost, adoption")?;
    Ok(())
}
