//! Condivisione di un elemento dal visualizzatore.
//!
//! Il file da condividere si prepara con l'export (`photocore::export`) in una
//! cartella temporanea della cache della libreria (`<libreria>/cache/share/`),
//! ripulita a ogni nuova condivisione da quanto ha più di un'ora e svuotata
//! all'apertura della libreria: gli originali non vengono mai toccati.
//! - RAW: JPEG con lo sviluppo e le regolazioni dell'app applicati;
//! - foto con modifiche (regolazioni dell'app o versione modificata di Apple
//!   Foto): JPEG con le modifiche, cioè quello che si vede nel visualizzatore;
//! - altre foto e video: l'originale identico bit per bit.
//!
//! Poi si apre la condivisione del sistema:
//! - macOS: `NSSharingServicePicker` (AirDrop, Messaggi, Mail…) ancorato al
//!   pulsante;
//! - Windows e Linux: per ora il file si mostra nel gestore dei file, da cui
//!   lo si condivide. Su Windows la finestra di condivisione nativa
//!   (`IDataTransferManagerInterop::ShowShareUIForWindow`) richiede WinRT
//!   asincrono (StorageFile) e non è verificabile senza una macchina Windows;
//!   su Linux non esiste una finestra di condivisione standard.

use crate::{blocking, AppState, R};
use photocore::export::{ExportOptions, Folders, Format};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use tauri::State;

/// Una preparazione alla volta: una pulizia sola e nomi delle sottocartelle
/// (con l'ora al millisecondo) mai uguali.
static PREPARING: Mutex<()> = Mutex::new(());

/// Formato del file da condividere per un elemento.
fn share_format(a: &photocore::db::AssetDetail) -> Format {
    if a.kind == "video" {
        return Format::Original;
    }
    let edited_image = matches!(
        (&a.edited_hash, &a.edited_ext),
        (Some(_), Some(e)) if !photocore::meta::VIDEO_EXT.contains(&e.as_str())
    );
    let adjusted = a
        .adjustments
        .as_deref()
        .and_then(photocore::edits::Adjustments::parse)
        .is_some();
    if a.kind == "raw" || adjusted || edited_image {
        Format::Jpeg
    } else {
        Format::Original
    }
}

/// Prepara il file da condividere e ne restituisce il percorso.
fn prepare(lib: &photocore::Library, id: i64) -> anyhow::Result<PathBuf> {
    let _guard = PREPARING.lock().unwrap_or_else(|p| p.into_inner());
    let a = lib.asset(id)?;
    let format = share_format(&a);
    let root = lib.root.join("cache").join("share");
    // Via le condivisioni di più di un'ora fa: quelle recenti possono essere
    // ancora in invio (AirDrop, Mail leggono il file dopo che il menu si è
    // chiuso). `remove_dir_all` non segue un eventuale collegamento
    // simbolico: toglie solo il collegamento.
    // Se `cache/share` stessa è un collegamento (a una cartella dell'utente)
    // non si entra: si toglie solo il collegamento e si ricrea la cartella.
    if std::fs::symlink_metadata(&root).is_ok_and(|m| m.file_type().is_symlink()) {
        // Su Windows un collegamento a cartella si toglie con `remove_dir`.
        std::fs::remove_file(&root).or_else(|_| std::fs::remove_dir(&root))?;
    }
    if let Ok(rd) = std::fs::read_dir(&root) {
        for e in rd.flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_none_or(|age| age > std::time::Duration::from_secs(3600));
            if old {
                let p = e.path();
                let res = if e.file_type().is_ok_and(|t| t.is_dir()) {
                    std::fs::remove_dir_all(&p)
                } else {
                    std::fs::remove_file(&p)
                };
                if let Err(err) = res {
                    log::warn!("condivisione vecchia non tolta: {err}");
                }
            }
        }
    }
    // Una sottocartella per condivisione: l'export non sovrascrive mai.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let dest = root.join(format!("{id}-{stamp}"));
    std::fs::create_dir_all(&dest)?;
    let opts = ExportOptions {
        format,
        apply_edits: format != Format::Original,
        quality: 92,
        max_side: None,
        folders: Folders::Flat,
        xmp: false,
        set_mtime: true,
        live_video: false,
        edited_copy: false,
    };
    let cancel = AtomicBool::new(false);
    let p = photocore::export::export(lib, &[id], &dest, &opts, &cancel, &mut |_| {})?;
    if p.failed > 0 {
        anyhow::bail!("{}", p.errors.join("\n"));
    }
    first_file(&dest)
}

/// L'unico file scritto dall'export nella cartella.
fn first_file(dir: &Path) -> anyhow::Result<PathBuf> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            return Ok(entry.path());
        }
    }
    anyhow::bail!("{}", photocore::tr!(InternalError))
}

/// Condivide un elemento. `x`, `y`, `w`, `h`: rettangolo del pulsante in
/// pixel CSS dall'angolo in alto a sinistra della finestra, per ancorare la
/// finestra di condivisione.
#[tauri::command]
pub async fn share_asset(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    id: i64,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> R<()> {
    let lib = state.lib()?;
    let path = blocking(move || prepare(&lib, id)).await?;
    // Valori dal webview: se non sono numeri finiti la finestra si ancora
    // a un punto qualunque invece che al pulsante.
    let rect = if [x, y, w, h].iter().all(|v| v.is_finite()) {
        (x, y, w, h)
    } else {
        (0.0, 0.0, 1.0, 1.0)
    };
    show(window, state, path, rect).await
}

#[cfg(target_os = "macos")]
async fn show(
    window: tauri::WebviewWindow,
    _state: State<'_, AppState>,
    path: PathBuf,
    rect: (f64, f64, f64, f64),
) -> R<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let w = window.clone();
    window
        .run_on_main_thread(move || {
            let _ = tx.send(mac::show_picker(&w, &path, rect));
        })
        .map_err(crate::e)?;
    // L'esito arriva dal thread principale (che non si blocca qui: attesa
    // fuori dal runtime async).
    tauri::async_runtime::spawn_blocking(move || rx.recv())
        .await
        .map_err(crate::e)?
        .map_err(crate::e)?
}

/// Windows e Linux: il file si mostra nel gestore dei file (vedi sopra).
#[cfg(not(target_os = "macos"))]
async fn show(
    _window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    path: PathBuf,
    _rect: (f64, f64, f64, f64),
) -> R<()> {
    crate::reveal(state, path.to_string_lossy().into_owned()).await
}

#[cfg(target_os = "macos")]
mod mac {
    use super::R;
    use objc2::rc::Retained;
    use objc2::AnyThread;
    use objc2_app_kit::{NSSharingServicePicker, NSWindow};
    use objc2_foundation::{NSArray, NSPoint, NSRect, NSRectEdge, NSSize, NSString, NSURL};
    use std::cell::RefCell;
    use std::path::Path;

    thread_local! {
        /// L'ultimo selettore aperto resta vivo finché non se ne apre un altro
        /// (AppKit non garantisce di trattenerlo mentre è visibile).
        static PICKER: RefCell<Option<Retained<NSSharingServicePicker>>> = const { RefCell::new(None) };
    }

    /// Apre il selettore di condivisione sotto il pulsante. Va chiamata sul
    /// thread principale.
    pub fn show_picker(
        window: &tauri::WebviewWindow,
        path: &Path,
        (x, y, w, h): (f64, f64, f64, f64),
    ) -> R<()> {
        let ptr = window.ns_window().map_err(crate::e)?;
        if ptr.is_null() {
            return Err(photocore::tr!(InternalError).into());
        }
        // SAFETY: `ns_window` restituisce la NSWindow della finestra, valida
        // finché la finestra esiste; siamo sul thread principale.
        let ns_window: &NSWindow = unsafe { &*ptr.cast::<NSWindow>() };
        let Some(view) = ns_window.contentView() else {
            return Err(photocore::tr!(InternalError).into());
        };
        // La pagina occupa tutta la vista del contenuto (barra del titolo
        // sovrapposta): i pixel CSS sono punti, con l'origine in alto a
        // sinistra; la vista di AppKit di norma ha l'origine in basso.
        let bounds = view.bounds();
        let flipped = view.isFlipped();
        let top = if flipped { y } else { bounds.size.height - y - h };
        let rect = NSRect::new(NSPoint::new(x, top), NSSize::new(w.max(1.0), h.max(1.0)));
        // Bordo inferiore del pulsante (nelle coordinate della vista).
        let edge = if flipped { NSRectEdge::MaxY } else { NSRectEdge::MinY };
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        let items = NSArray::from_retained_slice(&[Retained::into_super(Retained::into_super(url))]);
        // SAFETY: gli elementi sono NSURL, come previsto da `initWithItems:`.
        let picker =
            unsafe { NSSharingServicePicker::initWithItems(NSSharingServicePicker::alloc(), &items) };
        picker.showRelativeToRect_ofView_preferredEdge(rect, &view, edge);
        PICKER.with(|p| *p.borrow_mut() = Some(picker));
        Ok(())
    }
}
