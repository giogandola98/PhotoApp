//! Barra dei menu macOS: la stessa struttura del menu predefinito di Tauri,
//! ma con le voci nella lingua dell'interfaccia (con le parole che usa macOS).
//! Le azioni restano quelle native di AppKit (voci predefinite).

use photocore::tr;
use tauri::menu::{
    AboutMetadata, Menu, MenuItem, PredefinedMenuItem, Submenu, HELP_SUBMENU_ID, WINDOW_SUBMENU_ID,
};
use tauri::{AppHandle, Runtime};

/// Id della voce "Esporta libreria…": il clic diventa l'evento
/// "menu-export-library" per l'interfaccia (vedi `run`).
pub const EXPORT_LIBRARY: &str = "export-library";

/// Id della voce "Esci da PhotoApp". Non è la voce predefinita di AppKit:
/// quella manda `terminate:`, che chiude l'app senza passare dagli eventi di
/// chiusura di Tauri, quindi senza la conferma con un lavoro in corso. Questa
/// passa dallo stesso controllo (vedi `request_quit`).
pub const QUIT: &str = "quit";

pub fn build<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Menu<R>> {
    let pkg = app.package_info();
    let config = app.config();
    let about = AboutMetadata {
        name: Some(pkg.name.clone()),
        version: Some(pkg.version.to_string()),
        copyright: config.bundle.copyright.clone(),
        authors: config.bundle.publisher.clone().map(|p| vec![p]),
        ..Default::default()
    };
    let sep = || PredefinedMenuItem::separator(app);

    let app_menu = Submenu::with_items(
        app,
        pkg.name.clone(),
        true,
        &[
            &PredefinedMenuItem::about(app, Some(tr!(MenuAbout)), Some(about))?,
            &sep()?,
            &PredefinedMenuItem::services(app, Some(tr!(MenuServices)))?,
            &sep()?,
            &PredefinedMenuItem::hide(app, Some(tr!(MenuHide)))?,
            &PredefinedMenuItem::hide_others(app, Some(tr!(MenuHideOthers)))?,
            &PredefinedMenuItem::show_all(app, Some(tr!(MenuShowAll)))?,
            &sep()?,
            &MenuItem::with_id(app, QUIT, tr!(MenuQuit), true, Some("CmdOrCtrl+Q"))?,
        ],
    )?;
    let file_menu = Submenu::with_items(
        app,
        tr!(MenuFile),
        true,
        &[
            &MenuItem::with_id(
                app,
                EXPORT_LIBRARY,
                tr!(MenuExportLibrary),
                true,
                None::<&str>,
            )?,
            &sep()?,
            &PredefinedMenuItem::close_window(app, Some(tr!(MenuCloseWindow)))?,
        ],
    )?;
    let edit_menu = Submenu::with_items(
        app,
        tr!(MenuEdit),
        true,
        &[
            &PredefinedMenuItem::undo(app, Some(tr!(MenuUndo)))?,
            &PredefinedMenuItem::redo(app, Some(tr!(MenuRedo)))?,
            &sep()?,
            &PredefinedMenuItem::cut(app, Some(tr!(MenuCut)))?,
            &PredefinedMenuItem::copy(app, Some(tr!(MenuCopy)))?,
            &PredefinedMenuItem::paste(app, Some(tr!(MenuPaste)))?,
            &PredefinedMenuItem::select_all(app, Some(tr!(MenuSelectAll)))?,
        ],
    )?;
    // AppKit cambia da sé il titolo in "Esci da tutto schermo" (localizzato).
    let view_menu = Submenu::with_items(
        app,
        tr!(MenuView),
        true,
        &[&PredefinedMenuItem::fullscreen(
            app,
            Some(tr!(MenuEnterFullScreen)),
        )?],
    )?;
    // Con questi id Tauri li registra come menu Finestra e Aiuto di NSApp:
    // elenco delle finestre e campo di ricerca gestiti da macOS.
    let window_menu = Submenu::with_id_and_items(
        app,
        WINDOW_SUBMENU_ID,
        tr!(MenuWindow),
        true,
        &[
            &PredefinedMenuItem::minimize(app, Some(tr!(MenuMinimize)))?,
            &PredefinedMenuItem::maximize(app, Some(tr!(MenuZoom)))?,
            &sep()?,
            &PredefinedMenuItem::close_window(app, Some(tr!(MenuCloseWindow)))?,
        ],
    )?;
    let help_menu = Submenu::with_id_and_items(app, HELP_SUBMENU_ID, tr!(MenuHelp), true, &[])?;

    Menu::with_items(
        app,
        &[
            &app_menu,
            &file_menu,
            &edit_menu,
            &view_menu,
            &window_menu,
            &help_menu,
        ],
    )
}
