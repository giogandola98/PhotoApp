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
    lib.export(&[id], orig.path()).unwrap();
    // Una seconda esportazione non sovrascrive: crea "a (1).jpg".
    lib.export(&[id], orig.path()).unwrap();
    for name in ["a.jpg", "a (1).jpg"] {
        assert_eq!(std::fs::read(orig.path().join(name)).unwrap(), std::fs::read(src.path().join("a.jpg")).unwrap());
    }

    // Una scrittura fallita viene annullata e il catalogo resta utilizzabile.
    let r: anyhow::Result<()> = {
        let db = lib.db();
        db.atomic(|| {
            db.conn.execute("UPDATE assets SET favorite=1", [])?;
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
    assert!(lib.verify_all().unwrap().is_empty());

    // La pulizia automatica ignora gli elementi eliminati da poco.
    let other = lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0;
    lib.db().trash(&[other], Some(chrono::Utc::now().timestamp())).unwrap();
    assert_eq!(lib.empty_trash(Some(30 * 86400)).unwrap().0, 0);

    // Da una cartella si può reimportare (solo Apple Foto ricorda le eliminazioni).
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(p.imported, 2);
    assert!(blob.exists());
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
        db.conn.execute("DELETE FROM source_map", []).unwrap();
        db.conn.execute("DELETE FROM assets", []).unwrap();
        db.conn.execute("DELETE FROM blobs", []).unwrap();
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
