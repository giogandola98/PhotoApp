//! Flusso completo: import -> album -> regolazioni -> miniatura -> export.
use photocore::store::Damage;
use photocore::{import, Library};
use std::sync::atomic::AtomicBool;

fn write_jpeg(path: &std::path::Path, w: u32, h: u32) {
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        image::Rgb([(x % 256) as u8, (y % 256) as u8, 90])
    });
    let mut f = std::fs::File::create(path).unwrap();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut f, 88)
        .encode_image(&img)
        .unwrap();
}

/// MP4 minimo (ftyp + moov/mvhd) con la durata indicata: basta perché il
/// lettore di metadati ne ricavi la durata.
fn write_mp4(path: &std::path::Path, duration_ms: u32) {
    write_mp4_with(path, duration_ms, &[]);
}

/// Come `write_mp4`, con altri box dentro `moov` (es. i metadati di Apple).
fn write_mp4_with(path: &std::path::Path, duration_ms: u32, extra_moov: &[u8]) {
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
    let mut moov = boxed(b"mvhd", &mvhd);
    moov.extend_from_slice(extra_moov);
    out.extend(boxed(b"moov", &moov));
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
    assert_eq!(
        p.imported, 1,
        "il duplicato non deve essere importato due volte"
    );

    let id = lib.db().grid(photocore::db::Filter::All).unwrap()[0].0;
    // Album senza duplicare lo storage.
    let al = lib
        .db()
        .create_album("Prova", None, false, 0, None)
        .unwrap();
    lib.db().add_to_album(al, &[id]).unwrap();
    assert_eq!(lib.db().stats().unwrap().assets, 1);

    // Vista per id (gruppo sulla mappa).
    assert_eq!(lib.reader().grid_ids(&[id, 9999]).unwrap().len(), 1);

    let base = lib.thumbnail(id).unwrap();
    lib.db()
        .set_adjustments(id, Some(r#"{"exposure":1,"rot":90}"#))
        .unwrap();
    let edited = lib.thumbnail(id).unwrap();
    assert_ne!(base, edited);
    let t = image::open(&edited).unwrap();
    assert!(t.height() > t.width(), "la miniatura deve essere ruotata");
    assert!(lib.db().grid(photocore::db::Filter::All).unwrap()[0].7 > 0);

    let out = tempfile::tempdir().unwrap();
    let opts = photocore::export::ExportOptions {
        apply_edits: true,
        ..Default::default()
    };
    photocore::export::export(
        &lib,
        &[id],
        out.path(),
        &opts,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    let e = image::open(out.path().join("a.jpg")).unwrap();
    assert_eq!((e.width(), e.height()), (600, 800));

    let orig = tempfile::tempdir().unwrap();
    let plain = photocore::export::ExportOptions::default();
    photocore::export::export(
        &lib,
        &[id],
        orig.path(),
        &plain,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    // Una seconda esportazione non sovrascrive: crea "a (1).jpg".
    photocore::export::export(
        &lib,
        &[id],
        orig.path(),
        &plain,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    for name in ["a.jpg", "a (1).jpg"] {
        assert_eq!(
            std::fs::read(orig.path().join(name)).unwrap(),
            std::fs::read(src.path().join("a.jpg")).unwrap()
        );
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
    assert!(
        !lib.asset(id).unwrap().favorite,
        "la modifica doveva essere annullata"
    );
    lib.db().set_favorite(&[id], true).unwrap();
    assert!(lib.asset(id).unwrap().favorite);
}

#[test]
fn fast_jpeg_thumbnail() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("big.jpg");
    write_jpeg(&p, 4000, 3000);
    let img =
        photocore::thumbs::render(&p, photocore::meta::Kind::Image, "jpg", None, 512).unwrap();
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
    assert_eq!(
        grid.len(),
        2,
        "il video Live non compare come elemento a sé"
    );
    let photo = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .into_iter()
        .find(|g| g.6)
        .unwrap()
        .0;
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
    assert!(
        !blob.exists() && !vblob.exists(),
        "originale e video Live cancellati"
    );
    assert!(!lib.thumb_path(&a.hash).exists(), "miniatura cancellata");
    assert!(lib.asset(photo).is_err() && lib.asset(video.id).is_err());
    assert_eq!(
        lib.reader().grid(photocore::db::Filter::All).unwrap().len(),
        1,
        "l'altra foto resta"
    );
    assert!(lib
        .verify_originals(&AtomicBool::new(false), &|_, _| {})
        .unwrap()
        .corrupt
        .is_empty());

    // La pulizia automatica ignora gli elementi eliminati da poco.
    let other = lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0;
    lib.db()
        .trash(&[other], Some(chrono::Utc::now().timestamp()))
        .unwrap();
    assert_eq!(lib.empty_trash(Some(30 * 86400)).unwrap().0, 0);

    // Da una cartella si può reimportare (solo Apple Foto ricorda le
    // eliminazioni); ciò che è nel cestino torna nella libreria invece di
    // restarci (e sparire con la pulizia automatica).
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.restored, p.duplicates), (2, 1, 0));
    assert!(blob.exists());
    assert!(lib.reader().trashed_ids(None).unwrap().is_empty());
    assert_eq!(
        lib.reader().grid(photocore::db::Filter::All).unwrap().len(),
        2
    );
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
    assert_eq!(
        lib.reader()
            .grid(photocore::db::Filter::Videos)
            .unwrap()
            .len(),
        1
    );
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
    assert_eq!(
        p.imported, 1,
        "la nuova foto con lo stesso nome va importata"
    );
    assert_eq!(
        lib.reader().grid(photocore::db::Filter::All).unwrap().len(),
        2
    );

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
    let a = lib
        .asset(lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0)
        .unwrap();
    let blob = lib.store.path_for(&a.hash);
    // Il catalogo "dimentica" la foto (come dopo il ripristino di un backup vecchio).
    let forget = || {
        let db = lib.db();
        db.execute_raw("DELETE FROM source_map").unwrap();
        db.execute_raw("DELETE FROM assets").unwrap();
        db.execute_raw("DELETE FROM blobs").unwrap();
        // Un file appena scritto potrebbe essere di un import in corso: lo si invecchia.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&blob)
            .unwrap()
            .set_modified(old)
            .unwrap();
    };
    forget();
    assert_eq!(lib.orphans().unwrap().len(), 1);

    let p = lib
        .recover_orphans(&AtomicBool::new(false), &mut |_| {})
        .unwrap();
    assert_eq!(p.imported, 1);
    assert!(lib.orphans().unwrap().is_empty());
    let back = lib
        .asset(lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0)
        .unwrap();
    assert_eq!(back.hash, a.hash, "stesso contenuto, identico bit per bit");
    assert!(back.filename.ends_with(".jpg"));
    assert!(
        back.filename.starts_with("recovered-"),
        "nome nella lingua dell'app: {}",
        back.filename
    );
    assert!(blob.exists(), "l'originale resta al suo posto");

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
        db.set_text(id, Some("Tramonto & mare"), Some("Positano"))
            .unwrap();
        db.set_location(&[id], Some(40.628), Some(14.485)).unwrap();
        db.set_favorite(&[id], true).unwrap();
        let al = db.create_album("Estate", None, false, 0, None).unwrap();
        db.add_to_album(al, &[id]).unwrap();
        db.set_adjustments(id, Some(r#"{"exposure":0.5,"crop":[0,0,0.5,1]}"#))
            .unwrap();
    }

    // Originali identici, per album, con XMP.
    let o = ExportOptions {
        folders: Folders::Album,
        xmp: true,
        ..Default::default()
    };
    let p = export(
        &lib,
        &[id],
        out.path(),
        &o,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    let f = out.path().join("Estate/mare.jpg");
    assert_eq!(
        std::fs::read(&f).unwrap(),
        std::fs::read(src.path().join("mare.jpg")).unwrap()
    );
    let x = std::fs::read_to_string(out.path().join("Estate/mare.xmp")).unwrap();
    assert!(
        x.contains("Tramonto &amp; mare")
            && x.contains("Positano")
            && x.contains("<xmp:Rating>5")
            && x.contains("40,37.680000N")
            && x.contains("<rdf:li>Estate</rdf:li>")
    );
    assert!(x.contains("2023-08-14T18:00:00"));

    // JPEG ridotto con le modifiche (ritaglio a metà), per data.
    let o = ExportOptions {
        format: Format::Jpeg,
        max_side: Some(200),
        folders: Folders::Date,
        ..Default::default()
    };
    export(
        &lib,
        &[id],
        out.path(),
        &o,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    let img = image::open(out.path().join("2023/08/mare.jpg")).unwrap();
    assert_eq!(
        (img.width(), img.height()),
        (200, 200),
        "ritaglio 400x400 ridotto a 200"
    );

    // Annullato prima di iniziare: niente file.
    let cancel = AtomicBool::new(true);
    let p = export(
        &lib,
        &[id],
        &out.path().join("x"),
        &ExportOptions::default(),
        &cancel,
        &mut |_| {},
    )
    .unwrap();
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
                                                            // RAW di una coppia RAW+JPEG nel formato di Foto 5 (`_4`): elemento a sé.
    write_jpeg(&p.join("originals/A/UUID-A_4.dng"), 60, 40);
    // Video Live della versione modificata di C.
    write_mp4(&p.join("resources/renders/B/UUID-C_2_100_a.mov"), 2400);
    // File che non appartengono a nessun elemento: segnalati, non persi.
    write_jpeg(&p.join("originals/B/SCONOSCIUTO.jpeg"), 40, 40);
    std::fs::write(p.join("originals/B/UUID-C.aae"), b"<plist/>").unwrap();
    // File nascosti del sistema: ignorati.
    std::fs::write(p.join("originals/B/.DS_Store"), b"x").unwrap();
    // E: la sua render è identica alla foto A (deduplicata su A, che non è
    // una sua parte): il video Live della modifica non deve togliere ad A il
    // suo.
    std::fs::create_dir_all(p.join("resources/renders/A")).unwrap();
    write_jpeg(&p.join("originals/A/UUID-E.jpeg"), 90, 60);
    std::fs::copy(
        p.join("originals/A/UUID-A.jpeg"),
        p.join("resources/renders/A/UUID-E_1_201_a.jpeg"),
    )
    .unwrap();
    write_mp4(&p.join("resources/renders/A/UUID-E_2_100_a.mov"), 2200);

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
         INSERT INTO ZASSET VALUES (6,'UUID-E','A','UUID-E.jpeg',713746800,NULL,NULL,0,0,1,0,0);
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
    let r =
        photocore::applephotos::import_apple_photos(&lib, p, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
    assert_eq!(r.missing_originals, 1, "UUID-M non ha il file");
    assert_eq!(r.live_photos, 1);
    assert_eq!(r.edited, 2, "C ed E");
    assert_eq!(
        r.albums, 1,
        "solo gli album (non le cartelle), senza radice e cestinati"
    );

    let db = lib.reader();
    let all = db.grid(Filter::All).unwrap();
    // Foto A, il suo RAW, screenshot B, foto C, foto E e il video Live della
    // modifica di E (rimasto a sé: la render di E non è una sua parte). Il
    // video Live di A non è un elemento a sé.
    assert_eq!(all.len(), 6);
    // `UUID-C.aae` (modifiche di Foto) appartiene a C: non è "senza elemento".
    // Percorsi nel formato del sistema (su Windows con `\`).
    assert_eq!(
        r.unmatched,
        [std::path::Path::new("originals")
            .join("B")
            .join("SCONOSCIUTO.jpeg")
            .display()
            .to_string()]
    );
    assert!(
        r.progress
            .all_errors
            .iter()
            .any(|e| e.contains("SCONOSCIUTO.jpeg")),
        "nel registro dell'import"
    );
    let by_name = |n: &str| {
        all.iter()
            .map(|g| db.asset(g.0).unwrap().unwrap())
            .find(|a| a.filename == n)
            .unwrap_or_else(|| panic!("{n} mancante"))
    };
    let a = by_name("IMG_0001.JPG");
    assert_eq!(
        a.taken_at,
        1_692_036_000 + 7200,
        "ora locale dello scatto (UTC+2)"
    );
    assert!(a.favorite && a.live_video_id.is_some());
    assert_eq!(
        db.asset(a.live_video_id.unwrap())
            .unwrap()
            .unwrap()
            .duration_ms,
        Some(2500),
        "A tiene il suo video Live"
    );
    assert_eq!(a.title.as_deref(), Some("Tramonto"));
    assert_eq!(a.caption.as_deref(), Some("Positano dal mare"));
    assert!((a.lat.unwrap() - 40.628).abs() < 1e-9);
    let b = by_name("Screenshot 2023.png");
    assert!(b.screenshot && b.lat.is_none(), "-180 = nessuna posizione");
    assert_eq!(db.grid(Filter::Screenshots).unwrap().len(), 1);
    let c = by_name("IMG_0003.JPG");
    assert!(c.edited_hash.is_some());
    // Il video Live della modifica accompagna la render, non compare da solo.
    let render = db
        .asset(
            db.asset_id_by_hash(c.edited_hash.as_deref().unwrap())
                .unwrap()
                .expect("render nel catalogo"),
        )
        .unwrap()
        .unwrap();
    let edited_live = db
        .asset(render.live_video_id.expect("Live della modifica collegato"))
        .unwrap()
        .unwrap();
    assert_eq!(edited_live.ext, "mov");
    assert!(
        all.iter()
            .any(|g| db.asset(g.0).unwrap().unwrap().filename == "IMG_0001.DNG"),
        "il RAW _4 importato"
    );

    let albums = db.albums().unwrap();
    let folder = albums.iter().find(|x| x.name == "Viaggi").unwrap();
    let album = albums.iter().find(|x| x.name == "Vacanze").unwrap();
    assert!(folder.is_folder && album.parent_id == Some(folder.id));
    assert_eq!(db.grid(Filter::Album(album.id)).unwrap().len(), 2);

    // Un secondo import non duplica nulla.
    drop(db);
    let r2 =
        photocore::applephotos::import_apple_photos(&lib, p, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
    assert_eq!(r2.progress.imported, 0);
    assert_eq!(lib.reader().grid(Filter::All).unwrap().len(), 6);
}

/// Catalogo di Foto minimo con gli elementi indicati: (uuid, cartella, file).
fn apple_db(p: &std::path::Path, assets: &[(&str, &str, &str)]) {
    std::fs::create_dir_all(p.join("database")).unwrap();
    let c = rusqlite::Connection::open(p.join("database/Photos.sqlite")).unwrap();
    c.execute_batch(
        "CREATE TABLE ZASSET (Z_PK INTEGER PRIMARY KEY, ZUUID TEXT, ZDIRECTORY TEXT, ZFILENAME TEXT,
            ZDATECREATED REAL, ZLATITUDE REAL, ZLONGITUDE REAL, ZFAVORITE INTEGER, ZHIDDEN INTEGER,
            ZHASADJUSTMENTS INTEGER, ZTRASHEDSTATE INTEGER, ZKINDSUBTYPE INTEGER);
         CREATE TABLE ZADDITIONALASSETATTRIBUTES (Z_PK INTEGER PRIMARY KEY, ZASSET INTEGER,
            ZORIGINALFILENAME TEXT, ZTIMEZONEOFFSET INTEGER, ZTITLE TEXT, ZASSETDESCRIPTION INTEGER);
         CREATE TABLE ZGENERICALBUM (Z_PK INTEGER PRIMARY KEY, ZUUID TEXT, ZTITLE TEXT, ZKIND INTEGER,
            ZPARENTFOLDER INTEGER, ZTRASHEDSTATE INTEGER);",
    )
    .unwrap();
    for (i, (uuid, dir, file)) in assets.iter().enumerate() {
        c.execute(
            "INSERT INTO ZASSET VALUES (?1, ?2, ?3, ?4, 713728800, NULL, NULL, 0, 0, 0, 0, 0)",
            rusqlite::params![i as i64 + 1, uuid, dir, file],
        )
        .unwrap();
    }
}

#[test]
fn old_masters_layout_reports_no_unmatched_files() {
    let photos = tempfile::tempdir().unwrap();
    let p = photos.path();
    std::fs::create_dir_all(p.join("Masters/2019/01")).unwrap();
    write_jpeg(&p.join("Masters/2019/01/IMG_1.jpg"), 60, 40);
    // Nella struttura vecchia i nomi non dicono a chi appartengono: nessun
    // file si segnala come "senza elemento".
    write_jpeg(&p.join("Masters/2019/01/IMG_2.jpg"), 60, 40);
    apple_db(p, &[("U1", "2019/01", "IMG_1.jpg")]);
    let libdir = tempfile::tempdir().unwrap();
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    let r =
        photocore::applephotos::import_apple_photos(&lib, p, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
    assert_eq!(r.progress.imported, 1);
    assert!(r.unmatched.is_empty(), "{:?}", r.unmatched);
}

#[cfg(unix)]
#[test]
fn unreadable_apple_folders_are_reported_not_hidden_as_missing() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let photos = tempfile::tempdir().unwrap();
    let p = photos.path();
    std::fs::create_dir_all(p.join("originals/A")).unwrap();
    std::fs::create_dir_all(p.join("originals/L")).unwrap();
    write_jpeg(&p.join("originals/A/U1.jpeg"), 60, 40);
    write_jpeg(&p.join("originals/L/U2.jpeg"), 60, 40);
    apple_db(p, &[("U1", "A", "U1.jpeg"), ("U2", "L", "U2.jpeg")]);
    std::fs::set_permissions(
        p.join("originals/L"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let libdir = tempfile::tempdir().unwrap();
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    let r =
        photocore::applephotos::import_apple_photos(&lib, p, &AtomicBool::new(false), &mut |_| {});
    std::fs::set_permissions(
        p.join("originals/L"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let r = r.unwrap();
    assert_eq!(r.progress.unreadable, 1, "cartella non leggibile segnalata");
    assert!(
        r.progress.unreadable_dirs[0].contains("L"),
        "{:?}",
        r.progress.unreadable_dirs
    );
    assert_eq!(
        r.missing_originals, 0,
        "un permesso negato non è un originale mancante"
    );
    assert_eq!(r.progress.imported, 1);
    assert_eq!(
        r.progress.failed, 1,
        "l'elemento non leggibile è un errore visibile"
    );
}

/// Volti dall'import alle persone. Richiede i modelli e alcune foto:
/// PHOTOAPP_FACE_MODELS (cartella dei .onnx) e PHOTOAPP_FACE_SAMPLES
/// (almeno 3 foto della stessa persona, i cui nomi contengono "Obama").
#[test]
fn faces_become_persons() {
    let (Ok(models), Ok(samples)) = (
        std::env::var("PHOTOAPP_FACE_MODELS"),
        std::env::var("PHOTOAPP_FACE_SAMPLES"),
    ) else {
        eprintln!("modelli non disponibili, test saltato");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib.photoapp")).unwrap();
    import::import_folder(
        &lib,
        std::path::Path::new(&samples),
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    let m = photocore::faces::FaceModels::load(std::path::Path::new(&models)).unwrap();
    let mut last = (0, 0);
    lib.scan_faces(&m, &AtomicBool::new(false), &mut |d, t| last = (d, t))
        .unwrap();
    assert_eq!(last.0, last.1);
    // Lo stato del raggruppamento resta per la prossima analisi (niente
    // confronto di tutti i volti con tutti a ogni import)…
    assert!(lib.face_cluster_cached());
    // …e una nuova analisi senza nulla di nuovo lo riusa senza cambiare nulla.
    lib.scan_faces(&m, &AtomicBool::new(false), &mut |_, _| {})
        .unwrap();
    assert!(lib.face_cluster_cached());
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
    let first = lib
        .reader()
        .grid(photocore::db::Filter::Person(p.id))
        .unwrap()[0]
        .0;
    let face = lib
        .reader()
        .asset_faces(first)
        .unwrap()
        .into_iter()
        .find(|f| f.person_id == Some(p.id))
        .unwrap();
    lib.db().set_face_person(face.id, None).unwrap();
    lib.cluster_faces().unwrap();
    assert!(
        !lib.face_cluster_cached(),
        "persone cambiate: lo stato si ricalcola"
    );
    assert_eq!(
        lib.reader().search("giovanni").unwrap().len(),
        names.len() - 1,
        "il volto tolto a mano non torna"
    );
    assert!(lib.face_image(face.id).unwrap().exists());
}

/// File di backup del catalogo con quell'etichetta.
fn backups_labelled(lib: &Library, label: &str) -> Vec<String> {
    lib.backups()
        .into_iter()
        .map(|b| b.0)
        .filter(|n| n.contains(label))
        .collect()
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
    let a = lib
        .asset(lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0)
        .unwrap();
    assert!(lib.thumb_path(&a.hash).exists() && lib.small_thumb_path(&a.hash).exists());

    // Secondo import riuscito: il backup fatto prima viene eliminato.
    write_jpeg(&src.path().join("due.jpg"), 330, 200);
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.duplicates), (1, 1));
    assert!(p.unverified.is_empty());
    assert!(
        backups_labelled(&lib, BACKUP_BEFORE_IMPORT).is_empty(),
        "verifica riuscita: backup eliminato"
    );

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
    let guard = ImportGuard::begin(&lib, 1).unwrap();
    damage();
    let mut p = Progress {
        imported: 1,
        written: vec![written()],
        ..Default::default()
    };
    guard.finish(&lib, &mut p, &mut |_| {});
    assert!(
        p.unverified.is_empty() && p.errors.is_empty(),
        "{:?}",
        p.errors
    );
    assert!(
        lib.store
            .verify(&a.hash, photocore::store::Codec::parse(&a.codec).unwrap())
            .unwrap(),
        "riparato"
    );
    assert!(backups_labelled(&lib, BACKUP_BEFORE_IMPORT).is_empty());

    // Sorgente sparita: il file rovinato si elimina e l'elemento nato con
    // questo import esce dal catalogo (non riuscito: un nuovo import lo
    // riprova). Solo un elemento nato dopo l'inizio della guardia: uno che
    // c'era già non si toglie mai.
    let more = tempfile::tempdir().unwrap();
    write_jpeg(&more.path().join("tre.jpg"), 340, 200);
    let guard = ImportGuard::begin(&lib, 1).unwrap();
    import::import_folder(&lib, more.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let t = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .into_iter()
        .map(|g| lib.asset(g.0).unwrap())
        .find(|x| x.filename.ends_with("tre.jpg"))
        .expect("tre.jpg importata");
    let tblob = lib.store.path_for(&t.hash);
    let mut bytes = std::fs::read(&tblob).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&tblob, bytes).unwrap();
    std::fs::rename(
        more.path().join("tre.jpg"),
        libdir.path().join("tre-spostato.jpg"),
    )
    .unwrap();
    let mut p = Progress {
        imported: 1,
        written: vec![Written {
            hash: t.hash.clone(),
            codec: photocore::store::Codec::parse(&t.codec).unwrap(),
            source: more.path().join("tre.jpg"),
            ext: "jpg".into(),
            streaming: false,
            new_asset: true,
            orig_size: t.orig_size,
            stored_size: t.stored_size,
        }],
        ..Default::default()
    };
    guard.finish(&lib, &mut p, &mut |_| {});
    assert_eq!(p.unverified, ["tre.jpg"]);
    assert_eq!((p.imported, p.failed), (0, 1));
    assert!(p.all_errors.iter().any(|e| e.contains("tre.jpg")));
    assert!(!tblob.exists() && lib.asset(t.id).is_err());
    assert!(lib.reader().blob_codec(&t.hash).unwrap().is_none());
    assert!(
        blob.exists() && lib.asset(a.id).is_ok(),
        "uno.jpg c'era già: resta"
    );
    assert!(lib.orphans().unwrap().is_empty());
    let kept = backups_labelled(&lib, BACKUP_BEFORE_IMPORT);
    assert_eq!(kept.len(), 1, "backup conservato");
    // Il backup è un catalogo apribile con le due foto di prima.
    let db =
        photocore::db::Db::open_reader(&libdir.path().join("T.photoapp/backups").join(&kept[0]))
            .unwrap();
    assert_eq!(db.stats().unwrap().assets, 2);
    // Il file torna: un nuovo import lo riprende.
    std::fs::rename(
        libdir.path().join("tre-spostato.jpg"),
        more.path().join("tre.jpg"),
    )
    .unwrap();
    let p = import::import_folder(&lib, more.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(p.imported, 1);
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
        if p.phase == photocore::tr!(PhaseImporting)
            && p.done > 0
            && !cancel.load(std::sync::atomic::Ordering::Relaxed)
        {
            chunks += 1;
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    })
    .unwrap();
    assert_eq!(chunks, 1);
    assert!(p.cancelled);
    assert_eq!(p.imported, 48, "solo il primo blocco");
    assert_eq!(p.done, 48);
    assert_eq!(
        lib.reader().grid(photocore::db::Filter::All).unwrap().len(),
        48
    );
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
    let ids: Vec<i64> = lib
        .reader()
        .grid(Filter::All)
        .unwrap()
        .iter()
        .map(|g| g.0)
        .collect();
    let by_name = |n: &str| {
        ids.iter()
            .copied()
            .filter(|&i| lib.asset(i).unwrap().filename == n)
            .collect::<Vec<_>>()
    };
    {
        let db = lib.db();
        db.set_taken_at(&ids, Some(1_692_036_000), 0).unwrap(); // agosto 2023
        db.set_hidden(&by_name("nascosta.jpg"), true).unwrap();
        db.trash(&by_name("cestino.jpg"), Some(1)).unwrap();
        // Regolata nell'app: accanto all'originale anche la versione modificata.
        db.set_adjustments(by_name("nascosta.jpg")[0], Some(r#"{"exposure":0.5}"#))
            .unwrap();
    }
    let p = photocore::export::export_library(
        &lib,
        out.path(),
        true,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    assert_eq!(
        p.total, 3,
        "nascosta compresa, cestino escluso, video Live con la sua foto"
    );
    let dir = out.path().join("2023/08");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    // Stesso nome: il secondo diventa "IMG_1 (1)" (in ordine di data e di import).
    assert_eq!(
        names,
        [
            "IMG_1 (1).jpg",
            "IMG_1 (1).xmp",
            "IMG_1.jpg",
            "IMG_1.mov",
            "IMG_1.xmp",
            "nascosta (edited).jpg",
            "nascosta.jpg",
            "nascosta.xmp"
        ]
    );
    let edited = image::open(dir.join("nascosta (edited).jpg")).unwrap();
    assert_eq!(
        edited.width(),
        320,
        "versione modificata a piena risoluzione"
    );
    // Originali identici bit per bit, data del file = data di scatto.
    assert_eq!(
        std::fs::read(dir.join("IMG_1.jpg")).unwrap(),
        std::fs::read(src.path().join("a/IMG_1.jpg")).unwrap(),
        "la foto Live accanto al suo video"
    );
    assert_eq!(
        std::fs::read(dir.join("IMG_1 (1).jpg")).unwrap(),
        std::fs::read(src.path().join("b/IMG_1.jpg")).unwrap()
    );
    assert_eq!(
        std::fs::read(dir.join("nascosta.jpg")).unwrap(),
        std::fs::read(src.path().join("nascosta.jpg")).unwrap()
    );
    let mtime = std::fs::metadata(dir.join("nascosta.jpg"))
        .unwrap()
        .modified()
        .unwrap();
    let secs = mtime
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!(
        (secs - 1_692_036_000).abs() <= 14 * 3600,
        "data del file ≈ data di scatto"
    );

    // Senza versioni modificate: solo gli originali.
    let out2 = tempfile::tempdir().unwrap();
    let p = photocore::export::export_library(
        &lib,
        out2.path(),
        false,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    assert!(!out2.path().join("2023/08/nascosta (edited).jpg").exists());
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
    let ids: Vec<i64> = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .iter()
        .map(|g| g.0)
        .collect();
    let mut assets: Vec<_> = ids.iter().map(|&i| lib.asset(i).unwrap()).collect();
    assets.sort_by(|x, y| x.filename.cmp(&y.filename));
    let (a, b) = (assets[0].clone(), assets[1].clone());
    lib.db()
        .set_adjustments(b.id, Some(r#"{"exposure":0.5}"#))
        .unwrap();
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
    let bad = lib
        .rebuild(&AtomicBool::new(false), true, &|ph, d, t| {
            seen.lock().unwrap().push((ph, d, t))
        })
        .unwrap();
    assert_eq!(bad.corrupt, std::slice::from_ref(&b.hash));
    assert!(bad.unreadable.is_empty());
    let seen = seen.into_inner().unwrap();
    assert!(
        seen.contains(&(RebuildPhase::Verify, 2, 2))
            && seen.contains(&(RebuildPhase::Caches, 2, 2)),
        "{seen:?}"
    );
    let t = image::open(lib.thumb_path(&a.hash)).unwrap();
    assert_eq!(t.width().max(t.height()), 400, "miniatura rigenerata");
    let s = image::open(lib.small_thumb_path(&a.hash)).unwrap();
    assert_eq!(s.width().max(s.height()), 256);
    // Le miniature con le regolazioni ci sono, normale e piccola.
    assert!(lib
        .thumbnail(b.id)
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .contains('-'));
    assert!(lib.thumbnail_small(b.id).unwrap().exists());

    // Annullata: si ferma senza errori.
    let bad = lib
        .rebuild(&AtomicBool::new(true), true, &|_, _, _| {})
        .unwrap();
    assert!(bad.corrupt.is_empty() && bad.cancelled);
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
    let sof = bytes
        .windows(2)
        .position(|w| w == [0xFF, 0xC0])
        .expect("SOF0");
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
    lib.asset(lib.reader().grid(photocore::db::Filter::All).unwrap()[0].0)
        .unwrap()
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
    assert!(lib
        .store
        .verify(&a.hash, photocore::store::Codec::parse(&a.codec).unwrap())
        .unwrap());
    assert_eq!(lib.asset(a.id).unwrap().hash, a.hash);
}

#[test]
fn an_unreadable_catalog_row_never_stops_a_reimport() {
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let a = first(&lib);
    // Codec che questa versione non conosce (scritto da una più nuova o rovinato).
    let c = rusqlite::Connection::open(lib.root.join("library.db")).unwrap();
    c.execute("UPDATE blobs SET codec='futuro' WHERE hash=?1", [&a.hash])
        .unwrap();
    drop(c);
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(p.failed, 0, "{:?}", p.errors);
    assert_eq!(lib.asset(a.id).unwrap().hash, a.hash);
    assert!(lib.store.path_for(&a.hash).exists());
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
    lib.set_adjustments(a.id, Some(r#"{"exposure":1}"#))
        .unwrap();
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
        image::RgbImage::from_fn(300, 200, |x, y| image::Rgb([x as u8, y as u8, i as u8]))
            .save(src.path().join(n))
            .unwrap();
    }
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let ids: Vec<i64> = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .iter()
        .map(|g| g.0)
        .collect();
    let shown = lib.preview(ids[0]).unwrap().unwrap();
    let other = lib.preview_path(&lib.asset(ids[1]).unwrap().hash);
    assert!(!other.exists());
    let g = lib.cache_gen().unwrap();
    lib.rebuild(&AtomicBool::new(false), true, &|_, _, _| {})
        .unwrap();
    assert!(shown.exists(), "anteprima già vista: rigenerata");
    assert!(
        !other.exists(),
        "nessuna anteprima nuova per foto mai aperte"
    );
    assert!(lib.cache_gen().unwrap() > g);
}

#[test]
fn restore_backup_checks_names_and_keeps_cache_gen_growing() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let name = lib
        .reader()
        .backup(&root.join("library.db"), "manuale")
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for _ in 0..3 {
        lib.db().bump_cache_gen(0).unwrap();
    }
    let g = lib.cache_gen().unwrap();
    std::fs::create_dir_all(root.join("cache/faces/01")).unwrap();
    std::fs::write(root.join("cache/faces/01/1.jpg"), b"x").unwrap();
    drop(lib);
    // Nomi non validi: percorsi, file che non sono backup, backup inesistenti.
    std::fs::write(root.join("backups/altro.db"), b"x").unwrap();
    for bad in [
        "../library.db",
        "altro.db",
        "library-20000101-000000-nessuno.db",
        "library.db",
    ] {
        assert!(
            photocore::Library::restore_backup(&root, bad).is_err(),
            "{bad}"
        );
    }
    photocore::Library::restore_backup(&root, &name).unwrap();
    let lib = Library::open(&root).unwrap();
    assert!(
        lib.cache_gen().unwrap() > g,
        "il contatore non torna indietro col backup"
    );
    assert!(
        !root.join("cache/faces").exists(),
        "ritagli dei volti (per id) rimossi"
    );
    assert!(lib
        .backups()
        .iter()
        .any(|b| b.0.ends_with("-prima-del-ripristino.db")));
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
    std::fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let r = lib
        .recover_orphans(&AtomicBool::new(false), &mut |_| {})
        .unwrap();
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
    let age = |p: &std::path::Path| {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old)
            .unwrap()
    };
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
        std::fs::File::open(root.join("cache/.tmpDIR"))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let fresh = root.join("originals/.tmpNUOVO");
    std::fs::write(&fresh, b"x").unwrap();
    let (n, _) = lib.sweep_temps();
    assert_eq!(n, temps.len() + usize::from(cfg!(unix)));
    assert!(temps.iter().all(|t| !t.exists()) && !root.join("cache/.tmpDIR").exists());
    assert!(fresh.exists());

    // Copia di lavoro: identica, nuova; scade solo se anche le modifiche sono vecchie.
    let copy = lib.edit_copy(a.id).unwrap();
    assert_eq!(
        std::fs::read(&copy).unwrap(),
        std::fs::read(src.path().join("a.jpg")).unwrap()
    );
    assert!(
        std::fs::metadata(&copy)
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap()
            .as_secs()
            < 60
    );
    let sidecar = copy.with_file_name("a.jpg.xmp");
    std::fs::write(&sidecar, b"<x/>").unwrap();
    age(&copy);
    let max = photocore::library::EDIT_COPY_MAX_AGE;
    assert_eq!(
        lib.expire_edit_copies(max).0,
        0,
        "modifiche recenti: la copia resta"
    );
    age(&sidecar);
    assert_eq!(lib.expire_edit_copies(max).0, 1);
    assert!(
        !copy.exists() && sidecar.exists(),
        "le modifiche dell'editor restano"
    );
    // Riaprendo la foto nell'editor la copia torna.
    assert!(lib.edit_copy(a.id).unwrap().exists());
    // Un file salvato accanto dall'editor (esportazione) resta sempre; una
    // copia modificata dall'editor non è più identica all'originale: resta.
    let saved = copy.with_file_name("a-esportata.jpg");
    std::fs::write(&saved, b"lavoro dell'utente").unwrap();
    age(&copy);
    age(&saved);
    assert_eq!(lib.expire_edit_copies(max).0, 1);
    assert!(!copy.exists() && saved.exists(), "solo la copia di lavoro");
    let copy = lib.edit_copy(a.id).unwrap();
    std::fs::write(&copy, b"modificata dall'editor").unwrap();
    age(&copy);
    assert_eq!(lib.expire_edit_copies(max).0, 0);
    assert!(
        copy.exists() && saved.exists(),
        "modifiche dentro la copia: resta"
    );
    // La verifica che rigenera le cache non riscrive la copia modificata.
    lib.rebuild(&AtomicBool::new(false), true, &|_, _, _| {})
        .unwrap();
    assert_eq!(
        std::fs::read(&copy).unwrap(),
        b"modificata dall'editor",
        "la verifica non tocca il lavoro dell'editor"
    );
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
    let ids: Vec<i64> = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .iter()
        .map(|g| g.0)
        .collect();
    let out = tempfile::tempdir().unwrap();
    std::fs::write(out.path().join("IMG_0001.jpg"), b"gia qui").unwrap();
    let opts = photocore::export::ExportOptions {
        xmp: true,
        ..Default::default()
    };
    let p = photocore::export::export(
        &lib,
        &ids,
        out.path(),
        &opts,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!((p.done, p.errors.len()), (12, 0), "{:?}", p.errors);
    assert_eq!(
        std::fs::read(out.path().join("IMG_0001.jpg")).unwrap(),
        b"gia qui"
    );
    let jpgs = std::fs::read_dir(out.path())
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "jpg"))
        .count();
    assert_eq!(jpgs, 13);
    let mut hashes: Vec<String> = std::fs::read_dir(out.path())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.path().extension().is_some_and(|x| x == "jpg") && e.file_name() != "IMG_0001.jpg"
        })
        .map(|e| photocore::store::BlobStore::hash_bytes(&std::fs::read(e.path()).unwrap()))
        .collect();
    hashes.sort();
    hashes.dedup();
    assert_eq!(
        hashes.len(),
        12,
        "ogni foto esportata una volta, nessuna sovrascritta"
    );
}

#[test]
fn undecodable_photo_is_still_imported() {
    let src = tempfile::tempdir().unwrap();
    // Intestazione JPEG valida, poi dati illeggibili: la miniatura non si
    // può fare, ma l'originale va comunque messo al sicuro.
    let mut bad = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0,
    ];
    bad.extend(std::iter::repeat_n(0x5Au8, 4000));
    std::fs::write(src.path().join("rotta.jpg"), &bad).unwrap();
    let libdir = tempfile::tempdir().unwrap();
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.failed), (1, 0), "{:?}", p.errors);
    let a = first(&lib);
    let mut out = Vec::new();
    lib.store
        .copy_to(
            &a.hash,
            photocore::store::Codec::parse(&a.codec).unwrap(),
            &mut out,
        )
        .unwrap();
    assert_eq!(out, bad);
}

/// JPEG con l'identificativo di contenuto di Apple (MakerNote) in un APP1.
fn write_jpeg_with_content_id(path: &std::path::Path, w: u32, h: u32, id: &str) {
    write_jpeg(path, w, h);
    let jpeg = std::fs::read(path).unwrap();
    let mut seg = b"Exif\0\0".to_vec();
    seg.extend(photocore::meta::testdata::apple_makernote(id));
    let mut out = jpeg[..2].to_vec();
    out.extend([0xFF, 0xE1]);
    out.extend(((seg.len() + 2) as u16).to_be_bytes());
    out.extend(seg);
    out.extend(&jpeg[2..]);
    std::fs::write(path, out).unwrap();
}

#[test]
fn unrelated_short_video_with_same_name_stays_separate() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    // Stesso nome, video breve, ma identificativi diversi: non è una Live Photo.
    write_jpeg_with_content_id(&src.path().join("IMG_7.jpg"), 320, 240, "AAAA-1111");
    write_mp4_with(
        &src.path().join("IMG_7.mov"),
        2_000,
        &photocore::meta::testdata::quicktime_meta("BBBB-2222"),
    );
    // Identificativi uguali: Live Photo.
    write_jpeg_with_content_id(&src.path().join("IMG_8.jpg"), 330, 240, "CCCC-3333");
    write_mp4_with(
        &src.path().join("IMG_8.mov"),
        2_000,
        &photocore::meta::testdata::quicktime_meta("CCCC-3333"),
    );
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let grid = lib.reader().grid(photocore::db::Filter::All).unwrap();
    assert_eq!(grid.len(), 3, "IMG_7.jpg, IMG_7.mov e la Live IMG_8");
    let live: Vec<_> = grid
        .iter()
        .filter(|g| g.6)
        .map(|g| lib.asset(g.0).unwrap().filename)
        .collect();
    assert_eq!(live, ["IMG_8.jpg"]);
}

#[test]
fn damaged_original_is_reported_repaired_and_then_passes() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg", "b.jpg"]);
    let ids: Vec<i64> = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .iter()
        .map(|g| g.0)
        .collect();
    let mut assets: Vec<_> = ids.iter().map(|&i| lib.asset(i).unwrap()).collect();
    assets.sort_by(|x, y| x.filename.cmp(&y.filename));
    let (a, b) = (assets[0].clone(), assets[1].clone());
    // a: contenuto rovinato, stessa dimensione (lo trova solo la verifica).
    let blob = lib.store.path_for(&a.hash);
    let mut bytes = std::fs::read(&blob).unwrap();
    let n = bytes.len();
    bytes[n / 2] ^= 0x55;
    std::fs::write(&blob, bytes).unwrap();
    // b: sparito (illeggibile, non rovinato).
    let bblob = lib.store.path_for(&b.hash);
    std::fs::remove_file(&bblob).unwrap();

    let rep = lib
        .verify_originals(&AtomicBool::new(false), &|_, _| {})
        .unwrap();
    assert_eq!(rep.checked, 2);
    assert_eq!(rep.corrupt, std::slice::from_ref(&a.hash));
    assert_eq!(
        rep.unreadable
            .iter()
            .map(|u| u.0.clone())
            .collect::<Vec<_>>(),
        std::slice::from_ref(&b.hash)
    );
    let mut flagged = vec![
        (a.hash.clone(), Damage::Corrupt),
        (b.hash.clone(), Damage::Unreadable),
    ];
    flagged.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(
        lib.reader().damaged_hashes().unwrap(),
        flagged,
        "segnati nel catalogo, con il tipo"
    );
    // Registro completo nella cartella logs, scritto dalla verifica stessa.
    assert!(rep.log_file.as_ref().is_some_and(|p| p.exists()));
    assert!(rep.mark_error.is_none());
    let log = lib.write_verify_log(&rep).unwrap();
    assert!(log.starts_with(d.path().join("T.photoapp/logs")));
    assert!(log
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("verify-"));
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        text.contains("a.jpg") && text.contains("b.jpg") && text.contains(&a.hash),
        "{text}"
    );

    // Reimportando la sorgente entrambi si riparano.
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(
        (p.imported, p.repaired, p.failed),
        (0, 2, 0),
        "{:?}",
        p.errors
    );
    let rep = lib
        .verify_originals(&AtomicBool::new(false), &|_, _| {})
        .unwrap();
    assert!(
        rep.corrupt.is_empty() && rep.unreadable.is_empty(),
        "{rep:?}"
    );
    assert!(lib.reader().damaged_hashes().unwrap().is_empty());
}

#[test]
fn truncated_original_is_repaired_without_a_verification() {
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let a = first(&lib);
    let blob = lib.store.path_for(&a.hash);
    let bytes = std::fs::read(&blob).unwrap();
    std::fs::write(&blob, &bytes[..bytes.len() / 2]).unwrap();
    // La dimensione non torna con il catalogo: l'import lo ricontrolla.
    let p = import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!((p.imported, p.repaired), (0, 1));
    assert!(lib
        .store
        .verify(&a.hash, photocore::store::Codec::parse(&a.codec).unwrap())
        .unwrap());
}

#[test]
fn restored_backup_does_not_purge_its_trash_at_once() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let a = first(&lib);
    // Cestinata molto tempo fa, poi il backup.
    lib.db().trash(&[a.id], Some(1)).unwrap();
    let name = lib
        .reader()
        .backup(&root.join("library.db"), "manuale")
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    drop(lib);
    photocore::Library::restore_backup(&root, &name).unwrap();
    let lib = Library::open(&root).unwrap();
    // La pulizia dei 30 giorni non la elimina: il cestino riparte da ora.
    assert_eq!(lib.empty_trash(Some(30 * 86_400)).unwrap().0, 0);
    assert!(lib.asset(a.id).is_ok() && lib.store.path_for(&a.hash).exists());
}

#[test]
fn automatic_backup_copies_the_catalog_only_when_it_changed() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let backups = d.path().join("T.photoapp/backups");
    let autos = || {
        let mut v: Vec<String> = std::fs::read_dir(&backups)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with("-automatico.db"))
            .collect();
        v.sort();
        v
    };
    let age_all = || {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
        for n in autos() {
            std::fs::File::options()
                .write(true)
                .open(backups.join(n))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
    };
    // Primo: si fa. È un catalogo (non contiene originali).
    let made = lib.auto_backup_if_due().unwrap().expect("primo backup");
    let db = photocore::db::Db::open_reader(&made).unwrap();
    assert_eq!(db.grid(photocore::db::Filter::All).unwrap().len(), 1);
    drop(db);
    assert!(lib.recent_auto_backup());
    // Meno di 24 ore: niente.
    assert!(lib.auto_backup_if_due().unwrap().is_none());
    // Vecchio ma catalogo invariato (anche dopo una riapertura): niente.
    age_all();
    assert!(lib.auto_backup_if_due().unwrap().is_none());
    let root = d.path().join("T.photoapp");
    drop(lib);
    let lib = Library::open(&root).unwrap();
    assert!(
        lib.auto_backup_if_due().unwrap().is_none(),
        "una libreria ferma non accumula copie"
    );
    // Una modifica: alla prossima occasione si fa.
    lib.db().create_album("Mare", None, false, 0, None).unwrap();
    assert!(lib.auto_backup_if_due().unwrap().is_some());
    // Modifica rimasta da una sessione chiusa: conta anche dopo la riapertura.
    age_all();
    lib.db()
        .create_album("Monti", None, false, 0, None)
        .unwrap();
    drop(lib);
    let lib = Library::open(&root).unwrap();
    // Nomi al secondo: si aspetta che cambi per non sovrascrivere il precedente.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(lib.auto_backup_if_due().unwrap().is_some());
    // Se ne tengono 3.
    for i in 0..3 {
        age_all();
        lib.db()
            .create_album(&format!("A{i}"), None, false, 0, None)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(lib.auto_backup_if_due().unwrap().is_some());
    }
    assert_eq!(autos().len(), 3);
    // Mai originali né cache nella cartella dei backup.
    assert!(std::fs::read_dir(&backups)
        .unwrap()
        .flatten()
        .all(|e| e.file_name().to_string_lossy().ends_with(".db")));
}

#[cfg(unix)]
#[test]
fn originals_that_cannot_be_deleted_are_retried_at_open() {
    use std::os::unix::fs::PermissionsExt;
    // Da root i permessi non bloccano nulla: il caso non si può simulare.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let a = first(&lib);
    let blob = lib.store.path_for(&a.hash);
    let dir = blob.parent().unwrap().to_path_buf();
    lib.db().trash(&[a.id], Some(0)).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let (n, _) = lib.empty_trash(None).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(n, 1);
    assert!(blob.exists(), "non cancellabile adesso");
    assert_eq!(
        lib.reader().pending_deletes().unwrap(),
        std::slice::from_ref(&a.hash)
    );
    drop(lib);
    let lib = Library::open(d.path().join("T.photoapp")).unwrap();
    // In background dopo l'apertura (vedi `after_open_maintenance`).
    assert_eq!(lib.after_open_maintenance(), 1);
    assert!(!blob.exists(), "cancellato alla riapertura");
    assert!(lib.reader().pending_deletes().unwrap().is_empty());
    assert!(lib.orphans().unwrap().is_empty());
}

#[test]
fn edited_video_is_shown_and_played_as_a_video() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    write_mp4(&src.path().join("clip.mp4"), 30_000);
    write_mp4(&src.path().join("clip-modificato.mov"), 20_000);
    write_jpeg(&src.path().join("foto.jpg"), 200, 100);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let all: Vec<_> = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .iter()
        .map(|g| lib.asset(g.0).unwrap())
        .collect();
    let find = |n: &str| all.iter().find(|a| a.filename == n).unwrap().clone();
    let (clip, edit, foto) = (
        find("clip.mp4"),
        find("clip-modificato.mov"),
        find("foto.jpg"),
    );
    // Come una render di Apple Foto: la versione modificata del video.
    lib.db().set_edited(clip.id, &edit.hash, "mov").unwrap();
    assert_eq!(
        lib.playback(clip.id).unwrap(),
        (edit.hash.clone(), "mov".to_string())
    );
    assert_eq!(
        lib.playback(foto.id).unwrap(),
        (foto.hash.clone(), foto.ext.clone())
    );
    assert_eq!(
        lib.playback(edit.id).unwrap(),
        (edit.hash.clone(), edit.ext.clone())
    );
}

#[test]
fn small_imports_skip_the_catalog_copy_after_a_recent_automatic_backup() {
    use photocore::import::{ImportGuard, BACKUP_BEFORE_IMPORT};
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    // Senza backup automatico recente: copia del catalogo prima dell'import.
    let g = ImportGuard::begin(&lib, 1).unwrap();
    assert_eq!(backups_labelled(&lib, BACKUP_BEFORE_IMPORT).len(), 1);
    drop(g);
    for n in backups_labelled(&lib, BACKUP_BEFORE_IMPORT) {
        std::fs::remove_file(lib.root.join("backups").join(n)).unwrap();
    }
    lib.auto_backup_if_due()
        .unwrap()
        .expect("backup automatico");
    // Pochi file e backup automatico di oggi: nessuna copia in più.
    let g = ImportGuard::begin(&lib, 20).unwrap();
    assert!(backups_labelled(&lib, BACKUP_BEFORE_IMPORT).is_empty());
    drop(g);
    // Molti file: la copia si fa comunque.
    let _g = ImportGuard::begin(&lib, 21).unwrap();
    assert_eq!(backups_labelled(&lib, BACKUP_BEFORE_IMPORT).len(), 1);
}

// ---- Correzioni della 0.1.5 ----

#[test]
fn pending_deletes_never_remove_a_blob_the_catalog_knows() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let a = first(&lib);
    let blob = lib.store.path_for(&a.hash);
    // Ancora in uso: il file resta, la richiesta si dimentica.
    lib.db().add_pending_delete(&a.hash).unwrap();
    assert_eq!(lib.retry_pending_deletes(), 0);
    assert!(blob.exists());
    assert!(lib.reader().pending_deletes().unwrap().is_empty());
    // File già sparito: la richiesta si dimentica.
    let gone = "ee".repeat(32);
    lib.db().add_pending_delete(&gone).unwrap();
    assert_eq!(lib.retry_pending_deletes(), 0);
    assert!(lib.reader().pending_deletes().unwrap().is_empty());
    // Catalogo che non risponde: nulla si cancella, la richiesta resta.
    lib.db().add_pending_delete(&a.hash).unwrap();
    lib.db()
        .execute_raw("ALTER TABLE blobs RENAME TO blobs_altrove")
        .unwrap();
    assert_eq!(lib.retry_pending_deletes(), 0);
    assert!(
        blob.exists(),
        "un errore del catalogo non è un 'blob sconosciuto'"
    );
    lib.db()
        .execute_raw("ALTER TABLE blobs_altrove RENAME TO blobs")
        .unwrap();
    assert_eq!(
        lib.reader().pending_deletes().unwrap(),
        std::slice::from_ref(&a.hash)
    );
    // Un backup con una richiesta per un originale vivo, ripristinato: il
    // file resta e la richiesta del backup non vale più.
    let name = lib
        .reader()
        .backup(&root.join("library.db"), "manuale")
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    lib.db().remove_pending_delete(&a.hash).unwrap();
    drop(lib);
    Library::restore_backup(&root, &name).unwrap();
    let lib = Library::open(&root).unwrap();
    assert!(blob.exists());
    assert!(lib.reader().pending_deletes().unwrap().is_empty());
}

#[test]
fn hashes_from_the_catalog_never_delete_files_outside_the_store() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let victim = d.path().join("vittima.txt");
    std::fs::write(&victim, b"da non toccare").unwrap();
    // Senza il controllo degli hash, `originals/<primi 2>/<hash>` con questo
    // hash cadrebbe proprio sulla vittima: il test fallirebbe.
    const TRAVERSAL: &str = "../vittima.txt";
    let unguarded = root.join("originals").join(&TRAVERSAL[..2]).join(TRAVERSAL);
    assert_eq!(
        unguarded.canonicalize().unwrap(),
        victim.canonicalize().unwrap()
    );
    let absolute = victim.display().to_string();
    assert_eq!(
        root.join("originals").join(&absolute[..2]).join(&absolute),
        victim
    );
    for bad in [TRAVERSAL, &absolute, "ab"] {
        lib.db()
            .execute_raw(&format!(
                "INSERT INTO pending_deletes(hash) VALUES ('{bad}')"
            ))
            .unwrap();
    }
    drop(lib);
    let lib = Library::open(&root).unwrap();
    lib.after_open_maintenance();
    assert!(victim.exists());
    // Nemmeno un'eliminazione definitiva con un hash rovinato nel catalogo.
    let a = first(&lib);
    lib.db().execute_raw("PRAGMA foreign_keys = OFF").unwrap();
    lib.db()
        .execute_raw(&format!(
            "UPDATE blobs SET hash = '../vittima.txt' WHERE hash = '{}'",
            a.hash
        ))
        .unwrap();
    lib.db()
        .execute_raw(&format!(
            "UPDATE assets SET hash = '../vittima.txt' WHERE id = {}",
            a.id
        ))
        .unwrap();
    lib.db().trash(&[a.id], Some(0)).unwrap();
    lib.empty_trash(None).unwrap();
    assert!(victim.exists());
}

#[cfg(unix)]
#[test]
fn import_check_never_deletes_on_a_disk_error_or_an_existing_item() {
    use photocore::import::{ImportGuard, Progress, Written};
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let a = first(&lib);
    let codec = photocore::store::Codec::parse(&a.codec).unwrap();
    let blob = lib.store.path_for(&a.hash);
    let written = |new_asset: bool, source: std::path::PathBuf| Written {
        hash: a.hash.clone(),
        codec,
        source,
        ext: "jpg".into(),
        streaming: false,
        new_asset,
        orig_size: a.orig_size,
        stored_size: a.stored_size,
    };
    // Errore del disco nella rilettura (qui: una cartella al posto del
    // file): non è un contenuto rovinato. Niente riscritture né eliminazioni.
    let saved = std::fs::read(&blob).unwrap();
    std::fs::remove_file(&blob).unwrap();
    std::fs::create_dir(&blob).unwrap();
    let mut p = Progress {
        written: vec![written(true, src.path().join("sparito.jpg"))],
        ..Default::default()
    };
    ImportGuard::begin(&lib, 1)
        .unwrap()
        .finish(&lib, &mut p, &mut |_| {});
    assert!(blob.is_dir(), "non toccato");
    assert!(lib.asset(a.id).is_ok(), "ancora nel catalogo");
    assert_eq!(p.unverified, ["a.jpg"]);
    assert_eq!(
        lib.reader().damaged_hashes().unwrap(),
        [(a.hash.clone(), Damage::Unreadable)]
    );
    std::fs::remove_dir(&blob).unwrap();

    // Rovinato, sorgente sparita, ma l'elemento c'era già: il file resta.
    let mut bad = saved.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0xff;
    std::fs::write(&blob, &bad).unwrap();
    let mut p = Progress {
        written: vec![written(false, src.path().join("sparito.jpg"))],
        ..Default::default()
    };
    ImportGuard::begin(&lib, 1)
        .unwrap()
        .finish(&lib, &mut p, &mut |_| {});
    assert!(blob.exists() && lib.asset(a.id).is_ok());
    assert_eq!(
        lib.reader().damaged_hashes().unwrap(),
        [(a.hash.clone(), Damage::Corrupt)]
    );

    // Riscritto bene dalla sorgente ma il catalogo rifiuta la scrittura:
    // il file (ora integro) non si elimina.
    lib.db()
        .execute_raw(
            "CREATE TRIGGER no_blobs BEFORE UPDATE ON blobs BEGIN SELECT RAISE(ABORT, 'no'); END",
        )
        .unwrap();
    let mut p = Progress {
        written: vec![written(true, src.path().join("a.jpg"))],
        ..Default::default()
    };
    ImportGuard::begin(&lib, 1)
        .unwrap()
        .finish(&lib, &mut p, &mut |_| {});
    lib.db().execute_raw("DROP TRIGGER no_blobs").unwrap();
    assert!(blob.exists() && lib.store.verify(&a.hash, codec).unwrap());
    assert!(lib.asset(a.id).is_ok());
    assert_eq!(p.unverified, ["a.jpg"]);
}

#[cfg(unix)]
#[test]
fn removing_a_failed_import_that_cannot_be_deleted_is_retried() {
    use photocore::import::{ImportGuard, Progress, Written};
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["b.jpg"]);
    // La guardia comincia prima dell'import: l'elemento nasce con questo
    // import (id oltre quello d'inizio) e si può togliere.
    let guard = ImportGuard::begin(&lib, 1).unwrap();
    let more = tempfile::tempdir().unwrap();
    write_jpeg(&more.path().join("a.jpg"), 320, 200);
    import::import_folder(&lib, more.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let a = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .into_iter()
        .map(|g| lib.asset(g.0).unwrap())
        .find(|x| x.filename.ends_with("a.jpg"))
        .expect("a.jpg importata");
    let codec = photocore::store::Codec::parse(&a.codec).unwrap();
    let blob = lib.store.path_for(&a.hash);
    let mut bytes = std::fs::read(&blob).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&blob, &bytes).unwrap();
    let w = Written {
        hash: a.hash.clone(),
        codec,
        source: src.path().join("sparito.jpg"),
        ext: "jpg".into(),
        streaming: false,
        new_asset: true,
        orig_size: a.orig_size,
        stored_size: a.stored_size,
    };
    let dir = blob.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let mut p = Progress {
        imported: 1,
        written: vec![w],
        ..Default::default()
    };
    guard.finish(&lib, &mut p, &mut |_| {});
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(lib.asset(a.id).is_err(), "tolto dal catalogo");
    assert_eq!(
        lib.reader().pending_deletes().unwrap(),
        std::slice::from_ref(&a.hash)
    );
    drop(lib);
    let lib = Library::open(d.path().join("T.photoapp")).unwrap();
    assert_eq!(lib.after_open_maintenance(), 1);
    assert!(!blob.exists(), "cancellato alla riapertura");
}

#[test]
fn newer_backups_are_refused_before_touching_the_catalog() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let backup = lib
        .reader()
        .backup(&root.join("library.db"), "manuale")
        .unwrap();
    photocore::db::Db::open(&backup)
        .unwrap()
        .execute_raw("UPDATE meta SET value='99' WHERE key='schema_version'")
        .unwrap();
    let name = backup.file_name().unwrap().to_string_lossy().into_owned();
    drop(lib);
    let before = std::fs::read(root.join("library.db")).unwrap();
    let err = Library::restore_backup(&root, &name).unwrap_err();
    assert_eq!(
        photocore::error::kind_of(&err),
        Some(photocore::error::ErrorKind::TooNew)
    );
    assert_eq!(
        std::fs::read(root.join("library.db")).unwrap(),
        before,
        "catalogo non toccato"
    );
    assert!(backups_labelled(&Library::open(&root).unwrap(), "prima-del-ripristino").is_empty());
}

#[test]
fn restore_waits_until_no_old_instance_is_alive() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let a = first(&lib);
    let name = lib
        .reader()
        .backup(&root.join("library.db"), "manuale")
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    lib.db()
        .create_album("Dopo il backup", None, false, 0, None)
        .unwrap();
    lib.db().trash(&[a.id], Some(1)).unwrap();
    // Un'istanza aperta, ma anche una chiusa ancora in vita (es. la
    // manutenzione che non ha finito): le sue connessioni tengono aperto il
    // catalogo (su Windows non si potrebbe sostituire). Il ripristino si
    // rifiuta senza toccare nulla.
    assert!(Library::restore_backup(&root, &name).is_err());
    lib.close();
    let e = Library::restore_backup(&root, &name).unwrap_err();
    assert_eq!(e.to_string(), photocore::tr!(LibraryBusy));
    drop(lib);
    Library::restore_backup(&root, &name).unwrap();
    let lib = Library::open(&root).unwrap();
    assert!(lib
        .reader()
        .albums()
        .unwrap()
        .iter()
        .all(|x| x.name != "Dopo il backup"));
    assert!(lib.store.path_for(&a.hash).exists());
    assert!(lib.asset(a.id).is_ok());
}

#[test]
fn restoring_over_an_unreadable_catalog_keeps_its_wal() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let name = lib
        .reader()
        .backup(&root.join("library.db"), "manuale")
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    drop(lib);
    std::fs::write(root.join("library.db"), b"non un catalogo").unwrap();
    std::fs::write(root.join("library.db-wal"), b"ultime modifiche").unwrap();
    Library::restore_backup(&root, &name).unwrap();
    let saved: Vec<String> = std::fs::read_dir(root.join("backups"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let wal = saved
        .iter()
        .find(|n| n.ends_with("-danneggiato.db-wal"))
        .unwrap_or_else(|| panic!("WAL conservato: {saved:?}"));
    assert_eq!(
        std::fs::read(root.join("backups").join(wal)).unwrap(),
        b"ultime modifiche"
    );
    Library::open(&root).unwrap();
}

#[test]
fn small_import_skip_needs_an_unchanged_catalog_and_a_past_backup() {
    use photocore::import::{ImportGuard, BACKUP_BEFORE_IMPORT};
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let made = lib
        .auto_backup_if_due()
        .unwrap()
        .expect("backup automatico");
    assert!(lib.recent_auto_backup());
    // Il catalogo è cambiato dopo il backup: la copia si fa.
    lib.db()
        .create_album("Nuovo", None, false, 0, None)
        .unwrap();
    assert!(!lib.recent_auto_backup());
    drop(ImportGuard::begin(&lib, 1).unwrap());
    assert_eq!(backups_labelled(&lib, BACKUP_BEFORE_IMPORT).len(), 1);
    // Un backup con la data nel futuro non conta come recente.
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(86_400);
    std::fs::File::options()
        .write(true)
        .open(&made)
        .unwrap()
        .set_modified(future)
        .unwrap();
    lib.auto_backup_if_due()
        .unwrap()
        .expect("il backup 'futuro' è vecchio");
}

#[test]
fn verify_report_survives_a_catalog_that_refuses_the_marks() {
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let a = first(&lib);
    std::fs::remove_file(lib.store.path_for(&a.hash)).unwrap();
    lib.db()
        .execute_raw(
            "CREATE TRIGGER no_marks BEFORE INSERT ON damaged BEGIN SELECT RAISE(ABORT, 'no'); END",
        )
        .unwrap();
    let rep = lib
        .verify_originals(&AtomicBool::new(false), &|_, _| {})
        .unwrap();
    assert_eq!(rep.unreadable.len(), 1);
    assert!(rep.mark_error.is_some());
    assert!(!rep.cancelled, "finita, non interrotta");
    let log = rep.log_file.expect("registro scritto prima del catalogo");
    assert!(std::fs::read_to_string(log).unwrap().contains("a.jpg"));
    // Annullata prima di cominciare: interrotta.
    let rep = lib
        .verify_originals(&AtomicBool::new(true), &|_, _| {})
        .unwrap();
    assert!(rep.cancelled && rep.checked == 0);
}

#[test]
fn failing_automatic_backups_raise_a_warning() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let backups = d.path().join("T.photoapp/backups");
    let _ = std::fs::remove_dir_all(&backups);
    // Un file al posto della cartella dei backup: il backup non riesce.
    std::fs::write(&backups, b"x").unwrap();
    assert!(lib.auto_backup_if_due().is_err());
    assert!(lib.auto_backup_if_due().is_err());
    // Nessun backup riuscito (da mai): avviso con il conteggio.
    let w = lib.auto_backup_warning().expect("avviso");
    assert!(w.contains('2'), "{w}");
    std::fs::remove_file(&backups).unwrap();
    lib.auto_backup_if_due().unwrap().expect("di nuovo a posto");
    assert!(lib.auto_backup_warning().is_none());
}

#[test]
fn live_pairs_already_linked_stay_linked_on_reimport() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    let id = "8E8D3B5C-2F3A-4C3B-9D5E-0A1B2C3D4E5F";
    write_jpeg_with_content_id(&src.path().join("IMG_9.jpg"), 120, 80, id);
    write_mp4_with(
        &src.path().join("IMG_9.mov"),
        2000,
        &photocore::meta::testdata::quicktime_meta(id),
    );
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let grid = lib.reader().grid(photocore::db::Filter::All).unwrap();
    assert_eq!(grid.len(), 1, "foto e video della Live insieme");
    let photo = lib.asset(grid[0].0).unwrap();
    let clip = photo.live_video_id.expect("collegata");
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(lib.asset(photo.id).unwrap().live_video_id, Some(clip));
}

#[test]
fn preflight_reports_progress_respects_cancel_and_can_be_skipped() {
    use photocore::import::{preflight, ImportItem, ImportOptions, Progress};
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let items: Vec<ImportItem> = (0..3)
        .map(|i| ImportItem {
            path: src.path().join(format!("x{i}.jpg")),
            size: Some(10),
            ..Default::default()
        })
        .collect();
    let mut phases = Vec::new();
    assert!(preflight(
        &lib,
        &items,
        ImportOptions::default(),
        &AtomicBool::new(false),
        &Progress::default(),
        &mut |p| phases.push((p.phase.clone(), p.done))
    )
    .unwrap());
    assert_eq!(phases, [(photocore::tr!(PhasePreparing).to_string(), 3)]);
    assert!(
        !preflight(
            &lib,
            &items,
            ImportOptions::default(),
            &AtomicBool::new(true),
            &Progress::default(),
            &mut |_| {}
        )
        .unwrap(),
        "annullato"
    );
    // Spazio stimato enorme: rifiutato con un errore riconoscibile, a meno di "Importa comunque".
    let huge = vec![ImportItem {
        path: src.path().join("enorme.jpg"),
        size: Some(u64::MAX / 2),
        ..Default::default()
    }];
    let err = preflight(
        &lib,
        &huge,
        ImportOptions::default(),
        &AtomicBool::new(false),
        &Progress::default(),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(
        photocore::error::kind_of(&err),
        Some(photocore::error::ErrorKind::NoSpace)
    );
    let force = ImportOptions {
        skip_space_check: true,
    };
    assert!(preflight(
        &lib,
        &huge,
        force,
        &AtomicBool::new(false),
        &Progress::default(),
        &mut |_| {}
    )
    .unwrap());
    assert_eq!(
        import::space_needed(0),
        import::space_needed(0),
        "funzione pura"
    );
    assert!(import::space_needed(1000) > 1000);
}

#[test]
fn backups_in_the_same_second_never_collide() {
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let a = lib.backup_catalog("manuale").unwrap();
    let b = lib.backup_catalog("manuale").unwrap();
    assert_ne!(a, b);
    assert!(a.exists() && b.exists());
}

#[test]
fn export_reports_a_preparing_phase_first() {
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg", "b.jpg"]);
    let ids: Vec<i64> = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .iter()
        .map(|g| g.0)
        .collect();
    let out = tempfile::tempdir().unwrap();
    let mut seen = Vec::new();
    let p = photocore::export::export(
        &lib,
        &ids,
        out.path(),
        &Default::default(),
        &AtomicBool::new(false),
        &mut |p| seen.push(p.preparing),
    )
    .unwrap();
    assert_eq!(p.done, 2);
    assert!(
        seen.first() == Some(&true) && seen.last() == Some(&false),
        "{seen:?}"
    );
}

// ---- Correzioni della seconda review della 0.1.5 ----

/// Nome del file di un backup manuale appena fatto.
fn manual_backup(lib: &Library) -> String {
    lib.reader()
        .backup(&lib.root.join("library.db"), "manuale")
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

#[test]
fn pending_deletes_are_retried_after_opening_on_every_system() {
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    // Un originale non più nel catalogo, rimasto sul disco: si cancella.
    let gone = "ab".repeat(32);
    let file = lib.store.path_for(&gone);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"eliminato").unwrap();
    lib.db().add_pending_delete(&gone).unwrap();
    // Uno che non si può cancellare (al suo posto c'è una cartella): resta
    // da riprovare, su tutti i sistemi.
    let stuck = "cd".repeat(32);
    let dir = lib.store.path_for(&stuck);
    std::fs::create_dir_all(dir.join("dentro")).unwrap();
    lib.db().add_pending_delete(&stuck).unwrap();
    assert_eq!(lib.after_open_maintenance(), 1);
    assert!(!file.exists());
    assert!(dir.join("dentro").exists(), "una cartella non si cancella");
    assert_eq!(lib.reader().pending_deletes().unwrap(), vec![stuck]);
}

#[test]
fn restored_pending_deletes_never_remove_files_added_after_the_backup() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    // Nel backup: una richiesta per un hash che il catalogo del backup non
    // conosce. Dopo il ripristino quel file può essere un originale arrivato
    // più tardi (es. recuperato tra gli orfani): non va cancellato.
    let later = "ef".repeat(32);
    lib.db().add_pending_delete(&later).unwrap();
    let name = manual_backup(&lib);
    lib.db().remove_pending_delete(&later).unwrap();
    drop(lib);
    Library::restore_backup(&root, &name).unwrap();
    let lib = Library::open(&root).unwrap();
    let file = lib.store.path_for(&later);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"arrivato dopo").unwrap();
    assert_eq!(lib.after_open_maintenance(), 0);
    assert!(file.exists(), "richiesta del backup scartata al ripristino");
    assert!(lib.reader().pending_deletes().unwrap().is_empty());
}

#[test]
fn restore_works_without_a_catalog() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let a = first(&lib);
    let name = manual_backup(&lib);
    drop(lib);
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(root.join(format!("library.db{ext}")));
    }
    Library::restore_backup(&root, &name).unwrap();
    let lib = Library::open(&root).unwrap();
    assert!(lib.asset(a.id).is_ok());
    assert!(backups_labelled(&lib, "danneggiato").is_empty());
}

#[test]
fn broken_backups_leave_the_catalog_and_its_sidecars_untouched() {
    let src = tempfile::tempdir().unwrap();
    let (d, lib) = open_with(src.path(), &["a.jpg"]);
    let root = d.path().join("T.photoapp");
    let good = std::fs::read(root.join("backups").join(manual_backup(&lib))).unwrap();
    // Libreria aperta da un'altra istanza nello stesso processo: rifiutato.
    assert!(Library::restore_backup(&root, &manual_backup(&lib)).is_err());
    drop(lib);
    let snapshot = || {
        ["", "-wal", "-shm"].map(|ext| std::fs::read(root.join(format!("library.db{ext}"))).ok())
    };
    let before = snapshot();
    let backups = root.join("backups");
    let cases: [(&str, Vec<u8>); 3] = [
        (
            "library-20000101-000001-manuale.db",
            b"non un catalogo".to_vec(),
        ),
        (
            "library-20000101-000002-manuale.db",
            good[..good.len().min(2048)].to_vec(),
        ),
        ("library-20000101-000003-manuale.db", vec![0; 8192]),
    ];
    for (name, bytes) in &cases {
        std::fs::write(backups.join(name), bytes).unwrap();
        assert!(Library::restore_backup(&root, name).is_err(), "{name}");
        assert_eq!(snapshot(), before, "{name}: catalogo non toccato");
    }
    let names: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names
            .iter()
            .all(|n| !n.contains("ripristino") && !n.ends_with(".restore")),
        "nessun file temporaneo rimasto: {names:?}"
    );
    let lib = Library::open(&root).unwrap();
    assert!(backups_labelled(&lib, "prima-del-ripristino").is_empty());
    assert!(backups_labelled(&lib, "danneggiato").is_empty());
}

#[test]
fn folder_import_never_replaces_an_existing_live_pair() {
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["IMG_1.jpg"]);
    let photo = first(&lib);
    // Un video già collegato (es. da Apple Foto) a questa foto.
    let other_dir = tempfile::tempdir().unwrap();
    write_mp4(&other_dir.path().join("altro.mov"), 2_000);
    import::import_folder(&lib, other_dir.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let other = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .into_iter()
        .map(|g| g.0)
        .find(|&id| id != photo.id)
        .expect("video importato");
    lib.db().link_live(photo.id, other).unwrap();
    // Il video omonimo della foto arriva dopo: il collegamento resta.
    write_mp4(&src.path().join("IMG_1.mov"), 2_500);
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(lib.reader().live_video_id(photo.id).unwrap(), Some(other));
}

/// Un import non riuscito il cui contenuto coincide con quello di un
/// elemento che c'era già (doppione) non toglie mai né l'elemento né il
/// suo originale: il file resta, segnato rovinato.
#[test]
fn failed_import_never_removes_content_an_older_item_uses() {
    use photocore::import::{ImportGuard, Progress, Written};
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let a = first(&lib);
    let codec = photocore::store::Codec::parse(&a.codec).unwrap();
    let blob = lib.store.path_for(&a.hash);
    // La guardia comincia dopo: l'elemento c'era già prima dell'import.
    let guard = ImportGuard::begin(&lib, 1).unwrap();
    let mut bytes = std::fs::read(&blob).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&blob, &bytes).unwrap();
    // Annotato come nuovo (il caso peggiore): conta solo il catalogo.
    let mut p = Progress {
        imported: 1,
        written: vec![Written {
            hash: a.hash.clone(),
            codec,
            source: src.path().join("sparito.jpg"),
            ext: "jpg".into(),
            streaming: false,
            new_asset: true,
            orig_size: a.orig_size,
            stored_size: a.stored_size,
        }],
        ..Default::default()
    };
    guard.finish(&lib, &mut p, &mut |_| {});
    assert!(lib.asset(a.id).is_ok(), "l'elemento che c'era già resta");
    assert!(blob.exists(), "il suo originale resta");
    assert!(lib.reader().pending_deletes().unwrap().is_empty());
    assert_eq!(
        lib.reader().damaged_hashes().unwrap(),
        [(a.hash.clone(), Damage::Corrupt)]
    );
}

/// Un blocco di import annullato nel catalogo (qui un trigger rifiuta il
/// secondo elemento) non lascia nulla nell'avanzamento: niente originali
/// da ricontrollare, riparare o dimenticare, niente conteggi.
#[test]
fn a_rolled_back_chunk_leaves_no_bookkeeping() {
    use photocore::import::{ImportItem, Progress};
    let src = tempfile::tempdir().unwrap();
    write_jpeg(&src.path().join("a.jpg"), 300, 200);
    write_jpeg(&src.path().join("b.jpg"), 310, 200);
    let libdir = tempfile::tempdir().unwrap();
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    lib.db()
        .execute_raw(
            "CREATE TRIGGER no_second BEFORE INSERT ON assets
               WHEN (SELECT COUNT(*) FROM assets) >= 1
               BEGIN SELECT RAISE(ABORT, 'no'); END",
        )
        .unwrap();
    let items: Vec<ImportItem> = ["a.jpg", "b.jpg"]
        .iter()
        .map(|n| ImportItem {
            path: src.path().join(n),
            ..Default::default()
        })
        .collect();
    let mut p = Progress::default();
    let r = import::import_items(&lib, &items, &AtomicBool::new(false), &mut p, &mut |_| {});
    assert!(r.is_err());
    assert!(
        p.written.is_empty(),
        "nessuna riga: niente da ricontrollare"
    );
    assert_eq!((p.done, p.imported, p.repaired, p.bytes_in), (0, 0, 0, 0));
    lib.db().execute_raw("DROP TRIGGER no_second").unwrap();
    assert!(lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .is_empty());
}

/// Più file con lo stesso contenuto, il cui originale mancava: riparato
/// una volta, contato una volta.
#[test]
fn a_repaired_original_counts_once() {
    use photocore::import::{ImportItem, Progress};
    let src = tempfile::tempdir().unwrap();
    let (_d, lib) = open_with(src.path(), &["a.jpg"]);
    let a = first(&lib);
    std::fs::copy(src.path().join("a.jpg"), src.path().join("copia.jpg")).unwrap();
    std::fs::remove_file(lib.store.path_for(&a.hash)).unwrap();
    let items: Vec<ImportItem> = ["a.jpg", "copia.jpg", "a.jpg"]
        .iter()
        .map(|n| ImportItem {
            path: src.path().join(n),
            ..Default::default()
        })
        .collect();
    let mut p = Progress::default();
    import::import_items(&lib, &items, &AtomicBool::new(false), &mut p, &mut |_| {}).unwrap();
    assert!(lib.store.path_for(&a.hash).exists());
    assert_eq!(p.repaired, 1);
}

/// La stessa posizione per più elementi insieme, poi tolta; le posizioni non
/// valide si rifiutano senza toccare il catalogo.
#[test]
fn location_for_many_items() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    for (i, name) in ["a.jpg", "b.jpg", "c.jpg"].iter().enumerate() {
        write_jpeg(&src.path().join(name), 200 + i as u32 * 10, 100);
    }
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let ids: Vec<i64> = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .iter()
        .map(|g| g.0)
        .collect();
    assert_eq!(ids.len(), 3);
    let db = lib.db();
    let pos = |id| {
        let a = db.asset(id).unwrap().unwrap();
        (a.lat, a.lon)
    };
    db.set_location(&ids, Some(45.4642), Some(9.19)).unwrap();
    for &id in &ids {
        assert_eq!(pos(id), (Some(45.4642), Some(9.19)));
    }
    for (lat, lon) in [
        (Some(91.0), Some(0.0)),
        (Some(0.0), Some(-181.0)),
        (Some(f64::NAN), Some(0.0)),
        (Some(1.0), None),
        (None, Some(1.0)),
    ] {
        assert!(db.set_location(&ids, lat, lon).is_err());
    }
    for &id in &ids {
        assert_eq!(pos(id), (Some(45.4642), Some(9.19)));
    }
    db.set_location(&ids, None, None).unwrap();
    for &id in &ids {
        assert_eq!(pos(id), (None, None));
    }
}

/// Miglioramento automatico di più elementi: luce e colore calcolati e
/// salvati, ritaglio e rotazione conservati, video saltati, originali
/// intatti; uno Stop prima di cominciare non tocca niente.
#[test]
fn auto_enhance_many_items() {
    let src = tempfile::tempdir().unwrap();
    let libdir = tempfile::tempdir().unwrap();
    // Foto scure: il miglioramento deve schiarirle.
    // Contenuti diversi, altrimenti l'import le riconosce come doppioni.
    for (k, name) in ["scura1.jpg", "scura2.jpg"].iter().enumerate() {
        let img = image::RgbImage::from_fn(320, 240, |x, y| {
            let v = ((x + y + k as u32 * 7) % 60) as u8 + 10;
            image::Rgb([v, v, v])
        });
        img.save(src.path().join(name)).unwrap();
    }
    write_mp4(&src.path().join("clip.mp4"), 1500);
    let lib = Library::open(libdir.path().join("T.photoapp")).unwrap();
    import::import_folder(&lib, src.path(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    let ids: Vec<i64> = lib
        .reader()
        .grid(photocore::db::Filter::All)
        .unwrap()
        .iter()
        .map(|g| g.0)
        .collect();
    assert_eq!(ids.len(), 3);
    let originals: Vec<String> = ids.iter().map(|&id| lib.asset(id).unwrap().hash).collect();
    let photo = ids
        .iter()
        .copied()
        .find(|&id| lib.asset(id).unwrap().kind != "video")
        .unwrap();
    lib.set_adjustments(photo, Some(r#"{"rot":90,"crop":[0.1,0,0.8,1],"saturation":15}"#))
        .unwrap();

    // Stop prima di cominciare: niente cambia.
    let before: Vec<Option<String>> = ids.iter().map(|&id| lib.asset(id).unwrap().adjustments).collect();
    let stopped = lib
        .auto_adjust_many(&ids, &AtomicBool::new(true), &mut |_, _| {})
        .unwrap();
    assert!(stopped.cancelled && stopped.done == 0);
    let now: Vec<Option<String>> = ids.iter().map(|&id| lib.asset(id).unwrap().adjustments).collect();
    assert_eq!(before, now);
    // Un video non si migliora.
    let video = ids.iter().copied().find(|&id| lib.asset(id).unwrap().kind == "video").unwrap();
    assert!(lib.auto_adjust(video, None).is_err());

    // Id ripetuti contano una volta sola.
    let mut twice = ids.clone();
    twice.extend(&ids);
    let mut seen = Vec::new();
    let rep = lib
        .auto_adjust_many(&twice, &AtomicBool::new(false), &mut |d, t| seen.push((d, t)))
        .unwrap();
    assert_eq!((rep.done, rep.skipped, rep.failed), (2, 1, 0), "{rep:?}");
    assert_eq!(seen.last(), Some(&(3, 3)));
    for &id in &ids {
        let a = lib.asset(id).unwrap();
        if a.kind == "video" {
            assert!(a.adjustments.is_none());
            continue;
        }
        let adj = photocore::edits::Adjustments::parse(a.adjustments.as_deref().unwrap()).unwrap();
        assert!(adj.exposure > 0.3, "foto scura schiarita: {:?}", a.adjustments);
        if id == photo {
            assert_eq!(adj.rot, 90);
            assert_eq!(adj.crop, Some([0.1, 0.0, 0.8, 1.0]));
            assert_eq!(adj.saturation, 15.0);
        }
    }
    // Lo stesso calcolo per l'editor, senza salvare, anche sulla sola parte ritagliata.
    let one = lib.auto_adjust(photo, None).unwrap();
    assert!(one.exposure > 0.3);
    let geom = photocore::edits::Adjustments::parse(r#"{"crop":[0,0,0.5,0.5]}"#).unwrap();
    assert!(lib.auto_adjust(photo, Some(&geom)).is_ok());
    // Elemento nel cestino: saltato.
    lib.db().trash(&[photo], Some(1)).unwrap();
    let saved = lib.asset(photo).unwrap().adjustments;
    let rep = lib.auto_adjust_many(&[photo], &AtomicBool::new(false), &mut |_, _| {}).unwrap();
    assert_eq!((rep.done, rep.skipped), (0, 1));
    assert_eq!(lib.asset(photo).unwrap().adjustments, saved);
    lib.db().trash(&[photo], None).unwrap();
    // Regolazioni salvate illeggibili: errore, non si sovrascrivono.
    lib.set_adjustments(photo, Some("non json")).unwrap();
    let rep = lib.auto_adjust_many(&[photo, 999_999], &AtomicBool::new(false), &mut |_, _| {}).unwrap();
    assert_eq!((rep.done, rep.failed, rep.errors.len()), (0, 2, 2), "{rep:?}");
    assert_eq!(lib.asset(photo).unwrap().adjustments.as_deref(), Some("non json"));
    // Scrittura condizionata: con una versione vecchia non si scrive.
    let db = lib.db();
    let (_, ver, _) = db.adjustments_state(photo).unwrap().unwrap();
    assert!(!db.set_adjustments_if(photo, "{}", ver - 1).unwrap());
    assert!(db.set_adjustments_if(photo, "{}", ver).unwrap());
    drop(db);
    let after: Vec<String> = ids.iter().map(|&id| lib.asset(id).unwrap().hash).collect();
    assert_eq!(originals, after);
}
