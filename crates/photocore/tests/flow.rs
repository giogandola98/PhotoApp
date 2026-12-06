//! Flusso completo: import -> album -> regolazioni -> miniatura -> export.
use photocore::{import, Library};
use std::sync::atomic::AtomicBool;

fn write_jpeg(path: &std::path::Path, w: u32, h: u32) {
    let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 90]));
    let mut f = std::fs::File::create(path).unwrap();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut f, 88).encode_image(&img).unwrap();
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
    // Finto video Live accoppiato a IMG_1 (stesso nome).
    std::fs::write(src.path().join("IMG_1.mov"), b"finto video live").unwrap();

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
