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
    lib.export_edited(&[id], out.path()).unwrap();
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
