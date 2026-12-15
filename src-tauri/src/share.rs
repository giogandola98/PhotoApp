//! Sharing an item from the viewer.
//!
//! The file to share is prepared with the export (`photocore::export`) in a
//! temporary folder of the library cache (`<library>/cache/share/`), cleaned
//! of anything older than one hour at each new share and emptied when the
//! library opens: originals are never touched.
//! - RAW: JPEG with the app's development and adjustments applied;
//! - photos with edits (app adjustments or Apple Photos edited version): JPEG
//!   with the edits, i.e. what the viewer shows;
//! - other photos and videos: the original, bit-for-bit identical.
//!
//! Then the system share sheet opens:
//! - macOS: `NSSharingServicePicker` (AirDrop, Messages, Mail…) anchored to
//!   the button;
//! - Windows and Linux: for now the file is shown in the file manager, from
//!   which it can be shared. On Windows the native share window
//!   (`IDataTransferManagerInterop::ShowShareUIForWindow`) requires async
//!   WinRT (StorageFile) and cannot be verified without a Windows machine;
//!   Linux has no standard share window.

use crate::{blocking, AppState, R};
use photocore::export::{ExportOptions, Folders, Format, Version};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use tauri::State;

/// One preparation at a time: a single cleanup and subfolder names (with the
/// time to the millisecond) never equal.
static PREPARING: Mutex<()> = Mutex::new(());

/// Format of the file to share for an item.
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

/// Prepares the file to share and returns its path.
fn prepare(lib: &photocore::Library, id: i64) -> anyhow::Result<PathBuf> {
    let _guard = PREPARING.lock().unwrap_or_else(|p| p.into_inner());
    let a = lib.asset(id)?;
    let format = share_format(&a);
    let root = lib.root.join("cache").join("share");
    // If `cache/share` itself is a link (to a user folder), do not enter it:
    // remove only the link and recreate the folder.
    if std::fs::symlink_metadata(&root).is_ok_and(|m| m.file_type().is_symlink()) {
        // On Windows a directory link is removed with `remove_dir`.
        std::fs::remove_file(&root).or_else(|_| std::fs::remove_dir(&root))?;
    }
    // Remove shares older than one hour: recent ones may still be sending
    // (AirDrop, Mail read the file after the menu has closed).
    // `remove_dir_all` does not follow a symbolic link: it removes only the
    // link.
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
                    log::warn!("old share not removed: {err}");
                }
            }
        }
    }
    // One subfolder per share: the export never overwrites.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let dest = root.join(format!("{id}-{stamp}"));
    std::fs::create_dir_all(&dest)?;
    let opts = ExportOptions {
        format,
        version: if format == Format::Original {
            Version::Original
        } else {
            Version::Edited
        },
        quality: 92,
        max_side: None,
        folders: Folders::Flat,
        xmp: false,
        set_mtime: true,
        live_video: false,
    };
    let cancel = AtomicBool::new(false);
    let p = photocore::export::export(lib, &[id], &dest, &opts, &cancel, &mut |_| {})?;
    if p.failed > 0 {
        anyhow::bail!("{}", p.errors.join("\n"));
    }
    first_file(&dest)
}

/// The only file written by the export in the folder.
fn first_file(dir: &Path) -> anyhow::Result<PathBuf> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            return Ok(entry.path());
        }
    }
    anyhow::bail!("{}", photocore::tr!(InternalError))
}

/// Shares an item. `x`, `y`, `w`, `h`: button rectangle in CSS pixels from
/// the top-left corner of the window, to anchor the share window.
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
    // Values from the webview: if they are not finite numbers, the window is
    // anchored to an arbitrary point instead of the button.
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
    // The outcome comes from the main thread (which does not block here:
    // waiting outside the async runtime).
    tauri::async_runtime::spawn_blocking(move || rx.recv())
        .await
        .map_err(crate::e)?
        .map_err(crate::e)?
}

/// Windows and Linux: the file is shown in the file manager (see above).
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
        /// The last opened picker stays alive until another one opens
        /// (AppKit does not guarantee to retain it while it is visible).
        static PICKER: RefCell<Option<Retained<NSSharingServicePicker>>> = const { RefCell::new(None) };
    }

    /// Opens the share picker below the button. Must be called on the main
    /// thread.
    pub fn show_picker(
        window: &tauri::WebviewWindow,
        path: &Path,
        (x, y, w, h): (f64, f64, f64, f64),
    ) -> R<()> {
        let ptr = window.ns_window().map_err(crate::e)?;
        if ptr.is_null() {
            return Err(photocore::tr!(InternalError).into());
        }
        // SAFETY: `ns_window` returns the window's NSWindow, valid while the
        // window exists; we are on the main thread.
        let ns_window: &NSWindow = unsafe { &*ptr.cast::<NSWindow>() };
        let Some(view) = ns_window.contentView() else {
            return Err(photocore::tr!(InternalError).into());
        };
        // The page fills the whole content view (overlay title bar): CSS
        // pixels are points, with the origin at the top left; the AppKit view
        // usually has its origin at the bottom.
        let bounds = view.bounds();
        let flipped = view.isFlipped();
        let top = if flipped {
            y
        } else {
            bounds.size.height - y - h
        };
        let rect = NSRect::new(NSPoint::new(x, top), NSSize::new(w.max(1.0), h.max(1.0)));
        // Bottom edge of the button (in view coordinates).
        let edge = if flipped {
            NSRectEdge::MaxY
        } else {
            NSRectEdge::MinY
        };
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        let items =
            NSArray::from_retained_slice(&[Retained::into_super(Retained::into_super(url))]);
        // SAFETY: the items are NSURLs, as `initWithItems:` expects.
        let picker = unsafe {
            NSSharingServicePicker::initWithItems(NSSharingServicePicker::alloc(), &items)
        };
        picker.showRelativeToRect_ofView_preferredEdge(rect, &view, edge);
        PICKER.with(|p| *p.borrow_mut() = Some(picker));
        Ok(())
    }
}
