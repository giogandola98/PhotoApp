//! Flusso completo: import -> album -> regolazioni -> miniatura -> export.
use photocore::{import, Library};
use std::sync::atomic::AtomicBool;

fn write_jpeg(path: &std::path::Path, w: u32, h: u32) {
    let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 90]));
    let mut f = std::fs::File::create(path).unwrap();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut f, 88).encode_image(&img).unwrap();
}

/// MP4 minimo (ftyp + moov/mvhd) con la durata indicata: basta perché il
/// lettore di metadati ne ricavi la durata.
fn write_mp4(path: &std::path::Path, duration_ms: u32) {
    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }
    let mut mvhd = vec![0u8; 4 + 4 + 4]; // versione/flag, creazione, modifica
    mvhd.extend_from_slice(&1000u32.to_be_bytes()); // timescale: millisecondi
    mvhd.extend_from_slice(&duration_ms.to_be_bytes());
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd.extend_from_slice(&[0; 10]);
    for m in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        mvhd.extend_from_slice(&m.to_be_bytes());
    }
    mvhd.extend_from_slice(&[0; 24]);
    mvhd.extend_from_slice(&2u32.to_be_bytes());
    let mut out = boxed(b"ftyp", b"isom\0\0\x02\0isommp41");
    out.extend(boxed(b"moov", &boxed(b"mvhd", &mvhd)));
    std::fs::write(path, out).unwrap();
}

#[test]
fn import_edit_export() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    write_jpeg(&src.path().join("a.jpg"), 800, 600);
    std::fs::copy(src.path().join("a.jpg"), src.path().join("copia.jpg")).unwrap();

    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(p.imported, 1, "il duplicato non deve essere importato due volte");

    let id = lib.db().grid(photocore::db::Filter::All).unwrap()[0].0;
    // Album senza duplicare lo storage.
    let al = lib.db().create_album("Prova", None, false, 0, None).unwrap();
    lib.db().add_to_album(al, &[id]).unwrap();
    assert_eq!(lib.db().stats().unwrap().assets, 1);

    // Vista per id (gruppo sulla mappa).
    assert_eq!(lib.reader().grid_ids(&[id, 9999]).unwrap().len(), 1);

    let base = lib.thumbnail(id).unwrap();
    lib.db().set_adjustments(id, Some(r#"{"exposure":1,"rot":90}"#)).unwrap();
    let edited = lib.thumbnail(id).unwrap();
    assert_ne!(base, edited);
    let t = image::open(&edited).unwrap();
    assert!(t.height() > t.width(), "la miniatura deve essere ruotata");
    assert!(lib.db().grid(photocore::db::Filter::All).unwrap()[0].7 > 0);

    let out = tempfile::tempdir().unwrap();
    let opts = photocore::export::ExportOptions { apply_edits: true, ..Default::default() };
    photocore::export::export(&lib, &[id], out.path(), &opts, &AtomicBool::new(false), &mut |_| {}).unwrap();
    let e = image::open(out.path().join("a.jpg")).unwrap();
    assert_eq!((e.width(), e.height()), (600, 800));

    let orig = tempfile::tempdir().unwrap();
    let plain = photocore::export::ExportOptions::default();
    photocore::export::export(&lib, &[id], orig.path(), &plain, &AtomicBool::new(false), &mut |_| {}).unwrap();
    // Una seconda esportazione non sovrascrive: crea "a (1).jpg".
    photocore::export::export(&lib, &[id], orig.path(), &plain, &AtomicBool::new(false), &mut |_| {}).unwrap();
    for name in ["a.jpg", "a (1).jpg"] {
        assert_eq!(std::fs::read(orig.path().join(name)).unwrap(), std::fs::read(src.path().join("a.jpg")).unwrap());
    }

    // Una scrittura fallita viene annullata e il catalogo resta utilizzabile.
    let r: anyhow::Result<()> = {
        let db = lib.db();
        db.atomic(|| {
            db.set_favorite(&[id], true)?;
            anyhow::bail!("errore simulato")
        })
    };
    assert!(r.is_err());
    assert!(!lib.asset(id).unwrap().favorite, "la modifica doveva essere annullata");
    lib.db().set_favorite(&[id], true).unwrap();
    assert!(lib.asset(id).unwrap().favorite);
}

#[test]
fn fast_jpeg_thumbnail() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("big.jpg");
    write_jpeg(&p, 4000, 3000);
    let img = photocore::thumbs::render(&p, photocore::meta::Kind::Image, "jpg", None, 512).unwrap();
    assert_eq!((img.width(), img.height()), (512, 384));
}

#[test]
fn trash_purge_frees_space() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    write_jpeg(&src.path().join("IMG_1.jpg"), 640, 480);
    write_jpeg(&src.path().join("altra.jpg"), 300, 200);
    // Video Live (breve) accoppiato a IMG_1 per nome.
    write_mp4(&src.path().join("IMG_1.mov"), 2_500);

    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let grid = lib.reader().grid(photocore::db::Filter::All).unwrap();
    assert_eq!(grid.len(), 2, "il video Live non compare come elemento a sé");
    let photo = lib.reader().grid(photocore::db::Filter::All).unwrap().into_iter().find(|g| g.6).unwrap().0;
    let a = lib.asset(photo).unwrap();
    let video = lib.asset(a.live_video_id.unwrap()).unwrap();
    lib.thumbnail(photo).unwrap();
    let blob = lib.store.path_for(&a.hash);
    let vblob = lib.store.path_for(&video.hash);
    assert!(blob.exists() && vblob.exists());

    // Nel cestino il file resta; svuotando il cestino sparisce tutto.
    lib.db().trash(&[photo], Some(0)).unwrap();
    assert!(blob.exists());
    let (n, bytes) = lib.empty_trash(None).unwrap();
    assert_eq!(n, 1);
    assert!(bytes > 0);
    assert!(!blob.exists() && !vblob.exists(), "originale e video Live cancellati");
    assert!(!lib.thumb_path(&a.hash).exists(), "miniatura cancellata");
    assert!(lib.asset(photo).is_err() && lib.asset(video.id).is_err());
    assert_eq!(lib.reader().grid(photocore::db::Filter::All).unwrap().len(), 1, "l'altra foto resta");
    assert!(lib.verify_originals(&AtomicBool::new(false), &|_, _| {}).unwrap().is_empty());

    // La pulizia automatica ignora gli elementi eliminati da poco.
    let other = lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0;
    lib.db().trash(&[other], Some(chrono::Utc::now().timestamp())).unwrap();
    assert_eq!(lib.empty_trash(Some(30 * 86400)).unwrap().0, 0);

    // Da una cartella si può reimportare (solo Apple Foto ricorda le
    // eliminazioni); ciò che è nel cestino torna nella libreria invece di
    // restarci (e sparire con la pulizia automatica).
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.restored, p.duplicates), (2, 1, 0));
    assert!(blob.exists());
    assert!(lib.reader().trashed_ids(None).unwrap().is_empty());
    assert_eq!(lib.reader().grid(photocore::db::Filter::All).unwrap().len(), 2);
}

#[cfg(target_os = "macos")]
#[test]
fn video_thumbnail_without_ffmpeg() {
    // Un video di sistema qualsiasi: su macOS la miniatura arriva da Quick Look.
    let v = std::path::Path::new("/System/Library/CoreServices/ControlCenter.app/Contents/Resources/BentoGalleryIntroduction.mov");
    if !v.exists() {
        return;
    }
    let img = photocore::thumbs::render(v, photocore::meta::Kind::Video, "mov", None, 512).unwrap();
    assert!(img.width().max(img.height()) <= 512 && img.width() > 0);
}

#[test]
fn long_video_with_same_name_is_not_a_live_photo() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    write_jpeg(&src.path().join("Vacanze.jpg"), 320, 240);
    write_mp4(&src.path().join("Vacanze.mp4"), 20 * 60 * 1000);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let grid = lib.reader().grid(photocore::db::Filter::All).unwrap();
    assert_eq!(grid.len(), 2, "il video lungo resta visibile");
    assert!(grid.iter().all(|g| !g.6), "nessuna Live Photo");
    assert_eq!(lib.reader().grid(photocore::db::Filter::Videos).unwrap().len(), 1);
}

#[test]
fn reused_memory_card_imports_new_photos_with_same_names() {
    let card = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    let f = card.path().join("IMG_0001.JPG");
    write_jpeg(&f, 400, 300);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, card.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();

    // Scheda formattata: stesso nome, foto diversa.
    std::fs::remove_file(&f).unwrap();
    write_jpeg(&f, 500, 300);
    let p = import::import_folder(&lib, card.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(p.imported, 1, "la nuova foto con lo stesso nome va importata");
    assert_eq!(lib.reader().grid(photocore::db::Filter::All).unwrap().len(), 2);

    // Reimportare la stessa scheda senza cambiamenti non duplica nulla.
    let p = import::import_folder(&lib, card.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.duplicates), (0, 1));
}

#[test]
fn purge_ignores_items_not_in_trash() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    write_jpeg(&src.path().join("a.jpg"), 200, 100);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let id = lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0;
    assert_eq!(lib.purge(&[id]).unwrap(), (0, 0));
    assert!(lib.asset(id).is_ok());
}

#[test]
fn orphans_can_be_recovered_or_deleted() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    write_jpeg(&src.path().join("persa.jpg"), 320, 200);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let a = lib.asset(lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0).unwrap();
    let blob = lib.store.path_for(&a.hash);
    // Il catalogo "dimentica" la foto (come dopo il ripristino di un backup vecchio).
    let forget = || {
        let db = lib.db();
        db.execute_raw("DELETE FROM source_map").unwrap();
        db.execute_raw("DELETE FROM assets").unwrap();
        db.execute_raw("DELETE FROM blobs").unwrap();
        // Un file appena scritto potrebbe essere di un import in corso: lo si invecchia.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&blob).unwrap().set_modified(old).unwrap();
    };
    forget();
    assert_eq!(lib.orphans().unwrap().len(), 1);

    let p = lib.recover_orphans(&AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(p.imported, 1);
    assert!(lib.orphans().unwrap().is_empty());
    let back = lib.asset(lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0).unwrap();
    assert_eq!(back.hash, a.hash, "stesso contenuto, identico bit per bit");
    assert!(back.filename.ends_with(".jpg"));

    forget();
    let (n, bytes) = lib.delete_orphans().unwrap();
    assert_eq!(n, 1);
    assert!(bytes > 0 && !blob.exists());
}

#[test]
fn export_with_options() {
    use photocore::export::{export, ExportOptions, Folders, Format};
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    write_jpeg(&src.path().join("mare.jpg"), 800, 400);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let id = lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0;
    {
        let db = lib.db();
        db.set_taken_at(&[id], Some(1_692_036_000), 0).unwrap(); // 14/08/2023 18:00
        db.set_text(id, Some("Tramonto & mare"), Some("Positano")).unwrap();
        db.set_location(&[id], Some(40.628), Some(14.485)).unwrap();
        db.set_favorite(&[id], true).unwrap();
        let al = db.create_album("Estate", None, false, 0, None).unwrap();
        db.add_to_album(al, &[id]).unwrap();
        db.set_adjustments(id, Some(r#"{"exposure":0.5,"crop":[0,0,0.5,1]}"#)).unwrap();
    }

    // Originali identici, per album, con XMP.
    let o = ExportOptions { folders: Folders::Album, xmp: true, ..Default::default() };
    let p = export(&lib, &[id], out.path(), &o, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    let f = out.path().join("Estate/mare.jpg");
    assert_eq!(std::fs::read(&f).unwrap(), std::fs::read(src.path().join("mare.jpg")).unwrap());
    let x = std::fs::read_to_string(out.path().join("Estate/mare.xmp")).unwrap();
    assert!(x.contains("Tramonto &amp; mare") && x.contains("Positano") && x.contains("<xmp:Rating>5") && x.contains("40,37.680000N") && x.contains("<rdf:li>Estate</rdf:li>"));
    assert!(x.contains("2023-08-14T18:00:00"));

    // JPEG ridotto con le modifiche (ritaglio a metà), per data.
    let o = ExportOptions { format: Format::Jpeg, max_side: Some(200), folders: Folders::Date, ..Default::default() };
    export(&lib, &[id], out.path(), &o, &AtomicBool::new(false), &mut |_| {}).unwrap();
    let img = image::open(out.path().join("2023/08/mare.jpg")).unwrap();
    assert_eq!((img.width(), img.height()), (200, 200), "ritaglio 400x400 ridotto a 200");

    // Annullato prima di iniziare: niente file.
    let cancel = AtomicBool::new(true);
    let p = export(&lib, &[id], &out.path().join("x"), &ExportOptions::default(), &cancel, &mut |_| {}).unwrap();
    assert!(p.cancelled && p.done == 0);
}

/// Libreria di Apple Foto finta ma con lo schema reale (macOS 13-15):
/// controlla date, fusi, preferiti, titoli, Live Photo, modifiche,
/// screenshot, album in cartelle, cestino e originali mancanti.
#[test]
fn apple_photos_fixture() {
    use photocore::db::Filter;
    let photos = tempfile::tempdir().unwrap();
    let p = photos.path();
    std::fs::create_dir_all(p.join("database")).unwrap();
    std::fs::create_dir_all(p.join("originals/A")).unwrap();
    std::fs::create_dir_all(p.join("originals/B")).unwrap();
    std::fs::create_dir_all(p.join("resources/renders/B")).unwrap();
    write_jpeg(&p.join("originals/A/UUID-A.jpeg"), 300, 200);
    write_mp4(&p.join("originals/A/UUID-A_3.mov"), 2500);
    write_jpeg(&p.join("originals/B/UUID-B.png.jpeg"), 64, 48); // screenshot
    write_jpeg(&p.join("originals/B/UUID-C.jpeg"), 120, 80);
    write_jpeg(&p.join("resources/renders/B/UUID-C_1_201_a.jpeg"), 80, 80); // modificata
    write_jpeg(&p.join("originals/B/UUID-T.jpeg"), 50, 50); // nel cestino

    let c = rusqlite::Connection::open(p.join("database/Photos.sqlite")).unwrap();
    c.execute_batch(
        "CREATE TABLE ZASSET (Z_PK INTEGER PRIMARY KEY, ZUUID TEXT, ZDIRECTORY TEXT, ZFILENAME TEXT,
            ZDATECREATED REAL, ZLATITUDE REAL, ZLONGITUDE REAL, ZFAVORITE INTEGER, ZHIDDEN INTEGER,
            ZHASADJUSTMENTS INTEGER, ZTRASHEDSTATE INTEGER, ZKINDSUBTYPE INTEGER);
         CREATE TABLE ZADDITIONALASSETATTRIBUTES (Z_PK INTEGER PRIMARY KEY, ZASSET INTEGER,
            ZORIGINALFILENAME TEXT, ZTIMEZONEOFFSET INTEGER, ZTITLE TEXT, ZASSETDESCRIPTION INTEGER);
         CREATE TABLE ZASSETDESCRIPTION (Z_PK INTEGER PRIMARY KEY, ZLONGDESCRIPTION TEXT);
         CREATE TABLE ZGENERICALBUM (Z_PK INTEGER PRIMARY KEY, ZUUID TEXT, ZTITLE TEXT, ZKIND INTEGER,
            ZPARENTFOLDER INTEGER, ZTRASHEDSTATE INTEGER);
         CREATE TABLE Z_30ASSETS (Z_30ALBUMS INTEGER, Z_3ASSETS INTEGER, Z_FOK_3ASSETS INTEGER);
         -- 14/08/2023 18:00 UTC = 713728800 secondi dall'epoca Apple
         INSERT INTO ZASSET VALUES (1,'UUID-A','A','UUID-A.jpeg',713728800,40.628,14.485,1,0,0,0,0);
         INSERT INTO ZASSET VALUES (2,'UUID-B','B','UUID-B.png.jpeg',713732400,-180,-180,0,0,0,0,10);
         INSERT INTO ZASSET VALUES (3,'UUID-C','B','UUID-C.jpeg',713736000,NULL,NULL,0,0,1,0,0);
         INSERT INTO ZASSET VALUES (4,'UUID-T','B','UUID-T.jpeg',713739600,NULL,NULL,0,0,0,1,0);
         INSERT INTO ZASSET VALUES (5,'UUID-M','B','UUID-M.jpeg',713743200,NULL,NULL,0,0,0,0,0);
         INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (1,1,'IMG_0001.JPG',7200,'Tramonto',1);
         INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (2,2,'Screenshot 2023.png',7200,NULL,NULL);
         INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (3,3,'IMG_0003.JPG',7200,NULL,NULL);
         INSERT INTO ZASSETDESCRIPTION VALUES (1,'Positano dal mare');
         INSERT INTO ZGENERICALBUM VALUES (10,'ROOT',NULL,3999,NULL,0);
         INSERT INTO ZGENERICALBUM VALUES (11,'F-1','Viaggi',4000,10,0);
         INSERT INTO ZGENERICALBUM VALUES (12,'AL-1','Vacanze',2,11,0);
         INSERT INTO ZGENERICALBUM VALUES (13,'AL-2','Cestinato',2,10,1);
         INSERT INTO Z_30ASSETS VALUES (12,3,1);
         INSERT INTO Z_30ASSETS VALUES (12,1,2);",
    )
    .unwrap();
    drop(c);

    let libdir = tempfile::tempdir().unwrap();
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    let r = photocore::applephotos::import_apple_photos(&lib, p, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(r.missing_originals, 1, "UUID-M non ha il file");
    assert_eq!(r.live_photos, 1);
    assert_eq!(r.edited, 1);
    assert_eq!(r.albums, 1, "solo gli album (non le cartelle), senza radice e cestinati");

    let db = lib.reader();
    let all = db.grid(Filter::All).unwrap();
    assert_eq!(all.len(), 3, "foto A, screenshot B, foto C (il video Live non è un elemento a sé)");
    let by_name = |n: &str| {
        all.iter().map(|g| db.asset(g.0).unwrap().unwrap()).find(|a| a.filename == n).unwrap_or_else(|| panic!("{n} mancante"))
    };
    let a = by_name("IMG_0001.JPG");
    assert_eq!(a.taken_at, 1_692_036_000 + 7200, "ora locale dello scatto (UTC+2)");
    assert!(a.favorite && a.live_video_id.is_some());
    assert_eq!(a.title.as_deref(), Some("Tramonto"));
    assert_eq!(a.caption.as_deref(), Some("Positano dal mare"));
    assert!((a.lat.unwrap() - 40.628).abs() < 1e-9);
    let b = by_name("Screenshot 2023.png");
    assert!(b.screenshot && b.lat.is_none(), "-180 = nessuna posizione");
    assert_eq!(db.grid(Filter::Screenshots).unwrap().len(), 1);
    let c = by_name("IMG_0003.JPG");
    assert!(c.edited_hash.is_some());

    let albums = db.albums().unwrap();
    let folder = albums.iter().find(|x| x.name == "Viaggi").unwrap();
    let album = albums.iter().find(|x| x.name == "Vacanze").unwrap();
    assert!(folder.is_folder && album.parent_id == Some(folder.id));
    assert_eq!(db.grid(Filter::Album(album.id)).unwrap().len(), 2);

    // Un secondo import non duplica nulla.
    drop(db);
    let r2 = photocore::applephotos::import_apple_photos(&lib, p, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(r2.progress.imported, 0);
    assert_eq!(lib.reader().grid(Filter::All).unwrap().len(), 3);
}

/// Volti dall'import alle persone. Richiede i modelli e alcune foto:
/// PHOTOAPP_FACE_MODELS (cartella dei .onnx) e PHOTOAPP_FACE_SAMPLES
/// (almeno 3 foto della stessa persona, i cui nomi contengono "Obama").
#[test]
fn faces_become_persons() {
    let (Ok(models), Ok(samples)) = (std::env::var("PHOTOAPP_FACE_MODELS"), std::env::var("PHOTOAPP_FACE_SAMPLES")) else {
        eprintln!("modelli non disponibili, test saltato");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib.photoapp")).unwrap();
    import::import_folder(&lib, std::path::Path::new(&samples), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let m = photocore::faces::FaceModels::load(std::path::Path::new(&models)).unwrap();
    let mut last = (0, 0);
    lib.scan_faces(&m, &AtomicBool::new(false), &mut |d, t| last = (d, t)).unwrap();
    assert_eq!(last.0, last.1);
    let persons = lib.reader().persons(3).unwrap();
    assert_eq!(persons.len(), 1, "{persons:?}");
    let p = &persons[0];
    let names: Vec<String> = lib
        .reader()
        .grid(photocore::db::Filter::Person(p.id))
        .unwrap()
        .iter()
        .map(|g| lib.asset(g.0).unwrap().filename)
        .collect();
    assert!(names.iter().all(|n| n.contains("Obama")), "{names:?}");
    assert!(names.len() >= 3);
    // Nome, ricerca, correzione.
    lib.db().name_person(p.id, Some("Giovanni")).unwrap();
    assert_eq!(lib.reader().search("giovanni").unwrap().len(), names.len());
    let first = lib.reader().grid(photocore::db::Filter::Person(p.id)).unwrap()[0].0;
    let face = lib.reader().asset_faces(first).unwrap().into_iter().find(|f| f.person_id == Some(p.id)).unwrap();
    lib.db().set_face_person(face.id, None).unwrap();
    lib.cluster_faces().unwrap();
    assert_eq!(lib.reader().search("giovanni").unwrap().len(), names.len() - 1, "il volto tolto a mano non torna");
    assert!(lib.face_image(face.id).unwrap().exists());
}

/// File di backup del catalogo con quell'etichetta.
fn backups_labelled(lib: &Library, label: &str) -> Vec<String> {
    lib.backups().into_iter().map(|b| b.0).filter(|n| n.contains(label)).collect()
}

#[test]
fn import_is_a_safe_transaction() {
    use photocore::import::{ImportGuard, Progress, Written, BACKUP_BEFORE_IMPORT};
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    write_jpeg(&src.path().join("uno.jpg"), 320, 200);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    // Libreria vuota: niente da proteggere, nessun backup.
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(p.imported, 1);
    assert!(p.unverified.is_empty() && !p.cancelled);
    assert!(backups_labelled(&lib, BACKUP_BEFORE_IMPORT).is_empty());
    // Miniatura normale e piccola nate insieme all'import.
    let a = lib.asset(lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0).unwrap();
    assert!(lib.thumb_path(&a.hash).exists() && lib.small_thumb_path(&a.hash).exists());

    // Secondo import riuscito: il backup fatto prima viene eliminato.
    write_jpeg(&src.path().join("due.jpg"), 330, 200);
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.duplicates), (1, 1));
    assert!(p.unverified.is_empty());
    assert!(backups_labelled(&lib, BACKUP_BEFORE_IMPORT).is_empty(), "verifica riuscita: backup eliminato");

    // Un originale che non torna alla rilettura si riscrive dalla sorgente.
    let blob = lib.store.path_for(&a.hash);
    let damage = || {
        let mut bytes = std::fs::read(&blob).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        std::fs::write(&blob, bytes).unwrap();
    };
    let written = || Written {
        hash: a.hash.clone(),
        codec: photocore::store::Codec::parse(&a.codec).unwrap(),
        source: src.path().join("uno.jpg"),
        ext: "jpg".into(),
        streaming: false,
        new_asset: true,
        orig_size: a.orig_size,
        stored_size: a.stored_size,
    };
    let guard = ImportGuard::begin(&lib).unwrap();
    damage();
    let mut p = Progress { imported: 1, written: vec![written()], ..Default::default() };
    guard.finish(&lib, &mut p, &mut |_| {});
    assert!(p.unverified.is_empty() && p.errors.is_empty(), "{:?}", p.errors);
    assert!(lib.store.verify(&a.hash, photocore::store::Codec::parse(&a.codec).unwrap()).unwrap(), "riparato");
    assert!(backups_labelled(&lib, BACKUP_BEFORE_IMPORT).is_empty());

    // Sorgente sparita: il file rovinato si elimina e l'elemento appena
    // importato esce dal catalogo (non riuscito: un nuovo import lo riprova).
    let guard = ImportGuard::begin(&lib).unwrap();
    damage();
    std::fs::rename(src.path().join("uno.jpg"), libdir.path().join("uno-spostato.jpg")).unwrap();
    let mut p = Progress { imported: 1, written: vec![written()], ..Default::default() };
    guard.finish(&lib, &mut p, &mut |_| {});
    assert_eq!(p.unverified, ["uno.jpg"]);
    assert_eq!((p.imported, p.failed), (0, 1));
    assert!(p.all_errors.iter().any(|e| e.contains("uno.jpg")));
    assert!(!blob.exists() && lib.asset(a.id).is_err());
    assert!(lib.reader().blob_codec(&a.hash).unwrap().is_none());
    assert!(lib.orphans().unwrap().is_empty());
    let kept = backups_labelled(&lib, BACKUP_BEFORE_IMPORT);
    assert_eq!(kept.len(), 1, "backup conservato");
    // Il backup è un catalogo apribile con le due foto.
    let db = photocore::db::Db::open_reader(&libdir.path().join("T.photoapp/backups").join(&kept[0])).unwrap();
    assert_eq!(db.stats().unwrap().assets, 2);
    // Il file torna: un nuovo import lo riprende.
    std::fs::rename(libdir.path().join("uno-spostato.jpg"), src.path().join("uno.jpg")).unwrap();
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.duplicates), (1, 1));
}

#[test]
fn import_cancel_is_prompt_and_keeps_finished_chunks() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    for i in 0..110u32 {
        write_jpeg(&src.path().join(format!("f{i:03}.jpg")), 40 + i, 30);
    }
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    // Annullato già durante la scansione della cartella: nulla di importato.
    let cancel = AtomicBool::new(true);
    let p = import::import_folder(&lib, src.path(), &cancel, &mut |_| {}).unwrap();
    assert!(p.cancelled && p.imported == 0 && p.total == 0);

    // Annullato dopo il primo blocco: quanto già elaborato resta.
    let cancel = AtomicBool::new(false);
    let mut chunks = 0;
    let p = import::import_folder(&lib, src.path(), &cancel, &mut |p| {
        if p.done > 0 && !cancel.load(std::sync::atomic::Ordering::Relaxed) {
            chunks += 1;
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    })
    .unwrap();
    assert_eq!(chunks, 1);
    assert!(p.cancelled);
    assert_eq!(p.imported, 48, "solo il primo blocco");
    assert_eq!(p.done, 48);
    assert_eq!(lib.reader().grid(photocore::db::Filter::All).unwrap().len(), 48);
    // Riprendendo si importa il resto, senza doppioni.
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.duplicates, p.cancelled), (62, 48, false));
}

#[test]
fn export_whole_library() {
    use photocore::db::Filter;
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(src.path().join("a")).unwrap();
    std::fs::create_dir_all(src.path().join("b")).unwrap();
    // Due foto con lo stesso nome (in cartelle diverse) nello stesso mese, una Live.
    write_jpeg(&src.path().join("a/IMG_1.jpg"), 300, 200);
    write_mp4(&src.path().join("a/IMG_1.mov"), 2_000);
    write_jpeg(&src.path().join("b/IMG_1.jpg"), 310, 200);
    write_jpeg(&src.path().join("nascosta.jpg"), 320, 200);
    write_jpeg(&src.path().join("cestino.jpg"), 330, 200);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let ids: Vec<i64> = lib.reader().grid(Filter::All).unwrap().iter().map(|g| g.0).collect();
    let by_name = |n: &str| ids.iter().copied().filter(|&i| lib.asset(i).unwrap().filename == n).collect::<Vec<_>>();
    {
        let db = lib.db();
        db.set_taken_at(&ids, Some(1_692_036_000), 0).unwrap(); // agosto 2023
        db.set_hidden(&by_name("nascosta.jpg"), true).unwrap();
        db.trash(&by_name("cestino.jpg"), Some(1)).unwrap();
    }
    let p = photocore::export::export_library(&lib, out.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    assert_eq!(p.total, 3, "nascosta compresa, cestino escluso, video Live con la sua foto");
    let dir = out.path().join("2023/08");
    let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    // Stesso nome: il secondo diventa "IMG_1 (1)" (in ordine di data e di import).
    assert_eq!(names, ["IMG_1 (1).jpg", "IMG_1 (1).xmp", "IMG_1.jpg", "IMG_1.mov", "IMG_1.xmp", "nascosta.jpg", "nascosta.xmp"]);
    // Originali identici bit per bit, data del file = data di scatto.
    assert_eq!(std::fs::read(dir.join("IMG_1.jpg")).unwrap(), std::fs::read(src.path().join("a/IMG_1.jpg")).unwrap(), "la foto Live accanto al suo video");
    assert_eq!(std::fs::read(dir.join("IMG_1 (1).jpg")).unwrap(), std::fs::read(src.path().join("b/IMG_1.jpg")).unwrap());
    assert_eq!(std::fs::read(dir.join("nascosta.jpg")).unwrap(), std::fs::read(src.path().join("nascosta.jpg")).unwrap());
    let mtime = std::fs::metadata(dir.join("nascosta.jpg")).unwrap().modified().unwrap();
    let secs = mtime.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    assert!((secs - 1_692_036_000).abs() <= 14 * 3600, "data del file ≈ data di scatto");
}

#[test]
fn rebuild_verifies_originals_and_regenerates_caches() {
    use photocore::library::RebuildPhase;
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    write_jpeg(&src.path().join("a.jpg"), 400, 300);
    write_jpeg(&src.path().join("b.jpg"), 410, 300);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let ids: Vec<i64> = lib.reader().grid(photocore::db::Filter::All).unwrap().iter().map(|g| g.0).collect();
    let mut assets: Vec<_> = ids.iter().map(|&i| lib.asset(i).unwrap()).collect();
    assets.sort_by(|x, y| x.filename.cmp(&y.filename));
    let (a, b) = (assets[0].clone(), assets[1].clone());
    lib.db().set_adjustments(b.id, Some(r#"{"exposure":0.5}"#)).unwrap();
    // Cache rovinate o mancanti.
    std::fs::write(lib.thumb_path(&a.hash), b"rotto").unwrap();
    std::fs::remove_file(lib.small_thumb_path(&a.hash)).unwrap();
    // Originale danneggiato.
    let blob = lib.store.path_for(&b.hash);
    let mut bytes = std::fs::read(&blob).unwrap();
    let n = bytes.len();
    bytes[n / 2] ^= 0x55;
    std::fs::write(&blob, bytes).unwrap();

    let seen = std::sync::Mutex::new(Vec::new());
    let bad = lib.rebuild(&AtomicBool::new(false), &|ph, d, t| seen.lock().unwrap().push((ph, d, t))).unwrap();
    assert_eq!(bad, std::slice::from_ref(&b.hash));
    let seen = seen.into_inner().unwrap();
    assert!(seen.contains(&(RebuildPhase::Verify, 2, 2)) && seen.contains(&(RebuildPhase::Caches, 2, 2)), "{seen:?}");
    let t = image::open(lib.thumb_path(&a.hash)).unwrap();
    assert_eq!(t.width().max(t.height()), 400, "miniatura rigenerata");
    let s = image::open(lib.small_thumb_path(&a.hash)).unwrap();
    assert_eq!(s.width().max(s.height()), 256);
    // Le miniature con le regolazioni ci sono, normale e piccola.
    assert!(lib.thumbnail(b.id).unwrap().file_name().unwrap().to_string_lossy().contains('-'));
    assert!(lib.thumbnail_small(b.id).unwrap().exists());

    // Annullata: si ferma senza errori.
    let bad = lib.rebuild(&AtomicBool::new(true), &|_, _, _| {}).unwrap();
    assert!(bad.is_empty());
}

#[test]
fn small_thumbnail_without_big_regeneration() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    write_jpeg(&src.path().join("a.jpg"), 900, 600);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let id = lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0;
    let a = lib.asset(id).unwrap();
    // Cache svuotata: chiedendo la piccola nascono entrambe.
    std::fs::remove_file(lib.thumb_path(&a.hash)).unwrap();
    std::fs::remove_file(lib.small_thumb_path(&a.hash)).unwrap();
    let s = lib.thumbnail_small(id).unwrap();
    assert_eq!(image::open(&s).unwrap().width(), 256);
    assert!(lib.thumb_path(&a.hash).exists());
    // JPEG 4:2:0: il campionamento della crominanza è 2x2 per la luminanza.
    let bytes = std::fs::read(lib.thumb_path(&a.hash)).unwrap();
    let sof = bytes.windows(2).position(|w| w == [0xFF, 0xC0]).expect("SOF0");
    assert_eq!(bytes[sof + 11], 0x22, "luminanza 2x2 = crominanza 4:2:0");
}

fn open_with(src: &std::path::Path, names: &[&str]) -> (tempfile::TempDir, Library) {
    let libdir = tempfile::tempdir().unwrap();
    for (i, n) in names.iter().enumerate() {
        write_jpeg(&src.join(n), 300 + i as u32 * 10, 200);
    }
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src, &AtomicBool::new(false), &mut |_| {}).unwrap();
    (libdir, lib)
}

fn first(lib: &Library) -> photocore::db::AssetDetail {
    lib.asset(lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0).unwrap()
}

#[test]
fn reimport_restores_missing_original() {
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let a = first(&lib);
    let blob = lib.store.path_for(&a.hash);
    std::fs::remove_file(&blob).unwrap();
    // Già importato dalla stessa sorgente, ma senza originale: si riprende.
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.duplicates, p.failed), (0, 1, 0));
    assert!(blob.exists());
    assert!(lib.store.verify(&a.hash, photocore::store::Codec::parse(&a.codec).unwrap()).unwrap());
    assert_eq!(lib.asset(a.id).unwrap().hash, a.hash);
}

#[test]
fn caches_purge_and_adjustments_keep_disk_tidy() {
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let a = first(&lib);
    // Miniatura vuota (scrittura interrotta): conta come mancante.
    std::fs::write(lib.thumb_path(&a.hash), b"").unwrap();
    let t = lib.thumbnail(a.id).unwrap();
    assert!(std::fs::metadata(&t).unwrap().len() > 0);
    // Regolazioni tolte: spariscono anche le miniature che le riflettevano.
    lib.set_adjustments(a.id, Some(r#"{"exposure":1}"#)).unwrap();
    let adj = lib.thumbnail(a.id).unwrap();
    let adj_small = lib.thumbnail_small(a.id).unwrap();
    assert!(adj.exists() && adj_small.exists() && adj != t);
    lib.set_adjustments(a.id, None).unwrap();
    assert!(!adj.exists() && !adj_small.exists());
    assert_eq!(lib.thumbnail(a.id).unwrap(), t);
    // L'eliminazione definitiva fa cambiare il contatore delle cache.
    let g = lib.cache_gen().unwrap();
    lib.db().trash(&[a.id], Some(0)).unwrap();
    lib.empty_trash(None).unwrap();
    assert!(lib.cache_gen().unwrap() > g);
}

#[test]
fn rebuild_regenerates_only_existing_previews() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    // Il TIFF non si mostra direttamente nel webview: ha un'anteprima.
    for (i, n) in ["a.tif", "b.tif"].iter().enumerate() {
        image::RgbImage::from_fn(300, 200, |x, y| image::Rgb([x as u8, y as u8, i as u8])).save(src.path().join(n)).unwrap();
    }
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let ids: Vec<i64> = lib.reader().grid(photocore::db::Filter::All).unwrap().iter().map(|g| g.0).collect();
    let shown = lib.preview(ids[0]).unwrap().unwrap();
    let other = lib.preview_path(&lib.asset(ids[1]).unwrap().hash);
    assert!(!other.exists());
    let g = lib.cache_gen().unwrap();
    lib.rebuild(&AtomicBool::new(false), &|_, _, _| {}).unwrap();
    assert!(shown.exists(), "anteprima già vista: rigenerata");
    assert!(!other.exists(), "nessuna anteprima nuova per foto mai aperte");
    assert!(lib.cache_gen().unwrap() > g);
}

#[test]
fn restore_backup_checks_names_and_keeps_cache_gen_growing() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let name = lib.reader().backup(&root.join("library.db"), "manuale").unwrap().file_name().unwrap().to_string_lossy().into_owned();
    for _ in 0..3 {
        lib.db().bump_cache_gen(0).unwrap();
    }
    let g = lib.cache_gen().unwrap();
    std::fs::create_dir_all(root.join("cache/faces/01")).unwrap();
    std::fs::write(root.join("cache/faces/01/1.jpg"), b"x").unwrap();
    drop(lib);
    // Nomi non validi: percorsi, file che non sono backup, backup inesistenti.
    std::fs::write(root.join("backups/altro.db"), b"x").unwrap();
    for bad in ["../library.db", "altro.db", "library-20000101-000000-nessuno.db", "library.db"] {
        assert!(photocore::Library::restore_backup(&root, bad).is_err(), "{bad}");
    }
    photocore::Library::restore_backup(&root, &name).unwrap();
    let lib = Library::open(&root).unwrap();
    assert!(lib.cache_gen().unwrap() > g, "il contatore non torna indietro col backup");
    assert!(!root.join("cache/faces").exists(), "ritagli dei volti (per id) rimossi");
    assert!(lib.backups().iter().any(|b| b.0.ends_with("-prima-del-ripristino.db")));
}

#[test]
fn unrecognized_orphans_are_reported() {
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    // Un file nell'archivio che nessuno conosce e che non è una foto.
    let junk = b"non sono una foto".repeat(10);
    let h = photocore::store::BlobStore::hash_bytes(&junk);
    let p = lib.store.path_for(&h);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, &junk).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options().write(true).open(&p).unwrap().set_modified(old).unwrap();
    let r = lib.recover_orphans(&AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((r.unrecognized, r.failed, r.imported), (1, 1, 0));
    assert!(r.errors.iter().any(|e| e.contains(&h[..12])));
    assert!(p.exists(), "lasciato dov'è");
}

#[test]
fn temps_and_old_edit_copies_are_swept() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let a = first(&lib);
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(20 * 86_400);
    let age = |p: &std::path::Path| std::fs::File::options().write(true).open(p).unwrap().set_modified(old).unwrap();
    // Temporanei vecchi un po' ovunque, e uno recente che resta.
    let temps = [
        root.join("originals/.tmpA"),
        root.join(format!("originals/{}/.tmpB", &a.hash[..2])),
        root.join(format!("cache/thumbs/{}/.tmpC", &a.hash[..2])),
        root.join("backups/.library-20240101-000000-x.tmp"),
        root.join("library.db.restore"),
    ];
    for t in &temps {
        std::fs::create_dir_all(t.parent().unwrap()).unwrap();
        std::fs::write(t, b"x").unwrap();
        age(t);
    }
    // Una cartella si può aprire per cambiarne la data solo su Unix.
    #[cfg(unix)]
    {
        std::fs::create_dir_all(root.join("cache/.tmpDIR")).unwrap();
        std::fs::write(root.join("cache/.tmpDIR/recuperato.jpg"), b"x").unwrap();
        std::fs::File::open(root.join("cache/.tmpDIR")).unwrap().set_modified(old).unwrap();
    }
    let fresh = root.join("originals/.tmpNUOVO");
    std::fs::write(&fresh, b"x").unwrap();
    let (n, _) = lib.sweep_temps();
    assert_eq!(n, temps.len() + usize::from(cfg!(unix)));
    assert!(temps.iter().all(|t| !t.exists()) && !root.join("cache/.tmpDIR").exists());
    assert!(fresh.exists());

    // Copia di lavoro: identica, nuova; scade solo se anche le modifiche sono vecchie.
    let copy = lib.edit_copy(a.id).unwrap();
    assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(src.path().join("a.jpg")).unwrap());
    assert!(std::fs::metadata(&copy).unwrap().modified().unwrap().elapsed().unwrap().as_secs() < 60);
    let sidecar = copy.with_file_name("a.jpg.xmp");
    std::fs::write(&sidecar, b"<x/>").unwrap();
    age(&copy);
    let max = photocore::library::EDIT_COPY_MAX_AGE;
    assert_eq!(lib.expire_edit_copies(max).0, 0, "modifiche recenti: la copia resta");
    age(&sidecar);
    assert_eq!(lib.expire_edit_copies(max).0, 1);
    assert!(!copy.exists() && sidecar.exists(), "le modifiche dell'editor restano");
    // Riaprendo la foto nell'editor la copia torna.
    assert!(lib.edit_copy(a.id).unwrap().exists());
}

#[test]
fn parallel_export_never_overwrites() {
    let src = tempfile::tempdir().unwrap();
    // Stesso nome in sottocartelle diverse: contenuti diversi, stesso nome in uscita.
    for i in 0..12u32 {
        let d = src.path().join(format!("c{i}"));
        std::fs::create_dir_all(&d).unwrap();
        write_jpeg(&d.join("IMG_0001.jpg"), 200 + i, 100);
    }
    let libdir = tempfile::tempdir().unwrap();
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let ids: Vec<i64> = lib.reader().grid(photocore::db::Filter::All).unwrap().iter().map(|g| g.0).collect();
    let out = tempfile::tempdir().unwrap();
    std::fs::write(out.path().join("IMG_0001.jpg"), b"gia qui").unwrap();
    let opts = photocore::export::ExportOptions { xmp: true, ..Default::default() };
    let p = photocore::export::export(&lib, &ids, out.path(), &opts, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.done, p.errors.len()), (12, 0), "{:?}", p.errors);
    assert_eq!(std::fs::read(out.path().join("IMG_0001.jpg")).unwrap(), b"gia qui");
    let jpgs = std::fs::read_dir(out.path()).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "jpg")).count();
    assert_eq!(jpgs, 13);
    let mut hashes: Vec<String> = std::fs::read_dir(out.path())
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "jpg") && e.file_name() != "IMG_0001.jpg")
        .map(|e| photocore::store::BlobStore::hash_bytes(&std::fs::read(e.path()).unwrap()))
        .collect();
    hashes.sort();
    hashes.dedup();
    assert_eq!(hashes.len(), 12, "ogni foto esportata una volta, nessuna sovrascritta");
}

#[test]
fn undecodable_photo_is_still_imported() {
    let src = tempfile::tempdir().unwrap();
    // Intestazione JPEG valida, poi dati illeggibili: la miniatura non si
    // può fare, ma l'originale va comunque messo al sicuro.
    let mut bad = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0];
    bad.extend(std::iter::repeat_n(0x5Au8, 4000));
    std::fs::write(src.path().join("rotta.jpg"), &bad).unwrap();
    let libdir = tempfile::tempdir().unwrap();
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.failed), (1, 0), "{:?}", p.errors);
    let a = first(&lib);
    let mut out = Vec::new();
    lib.store.copy_to(&a.hash, photocore::store::Codec::parse(&a.codec).unwrap(), &mut out).unwrap();
    assert_eq!(out, bad);
}
