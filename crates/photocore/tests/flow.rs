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
    assert_eq!(std::fs::read(orig.path().join("a.jpg")).unwrap(), std::fs::read(src.path().join("a.jpg")).unwrap());
}
