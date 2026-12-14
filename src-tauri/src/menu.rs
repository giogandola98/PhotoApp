//! Barra dei menu nativa, con le voci nella lingua dell'interfaccia.
//! - macOS: la stessa struttura del menu predefinito di Tauri (con le parole
//!   che usa macOS) più il menu Opzioni; le azioni di sistema restano quelle
//!   native di AppKit (voci predefinite).
//! - Windows e Linux: File, Opzioni, Aiuto.
//!
//! Le voci dell'app non fanno nulla qui: ognuna manda all'interfaccia
//! l'evento "menu-action" con il proprio id (vedi [`ACTIONS`]).

use photocore::tr;
use tauri::menu::{AboutMetadata, Menu, MenuItem, PredefinedMenuItem, Submenu};
#[cfg(target_os = "macos")]
use tauri::menu::{HELP_SUBMENU_ID, WINDOW_SUBMENU_ID};
use tauri::{AppHandle, Runtime};

/// Id delle voci che l'interfaccia gestisce (evento "menu-action"). Ogni id
/// deve avere il suo gestore in `src/main.ts` (vedi il test in fondo).
pub const VERIFY: &str = "verify";
pub const CATALOG_BACKUPS: &str = "catalog-backups";
pub const EXPORT_LIBRARY: &str = "export-library";
pub const FIND_ORPHANS: &str = "find-orphans";
pub const CHECK_UPDATES: &str = "check-updates";
pub const BACKUP_SETTINGS: &str = "backup-settings";
pub const BACKUP_NOW: &str = "backup-now";
pub const BACKUP_RESTORE: &str = "backup-restore";
/// Riga di stato della copia di sicurezza (disabilitata, solo testo).
const BACKUP_STATUS: &str = "backup-status";

/// Tutte le voci che diventano "menu-action".
pub const ACTIONS: &[&str] = &[
    VERIFY,
    CATALOG_BACKUPS,
    EXPORT_LIBRARY,
    FIND_ORPHANS,
    CHECK_UPDATES,
    BACKUP_SETTINGS,
    BACKUP_NOW,
    BACKUP_RESTORE,
];

/// Id della voce "Esci da PhotoApp". Non è la voce predefinita di AppKit:
/// quella manda `terminate:`, che chiude l'app senza passare dagli eventi di
/// chiusura di Tauri, quindi senza la conferma con un lavoro in corso. Questa
/// passa dallo stesso controllo (vedi `request_quit`).
pub const QUIT: &str = "quit";

/// Menu Opzioni, uguale su tutte le piattaforme.
fn options_menu<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Submenu<R>> {
    let item = |id: &str, text: &str| MenuItem::with_id(app, id, text, true, None::<&str>);
    Submenu::with_items(
        app,
        tr!(MenuOptions),
        true,
        &[
            &item(VERIFY, tr!(MenuVerify))?,
            &item(CATALOG_BACKUPS, tr!(MenuCatalogBackups))?,
            &item(EXPORT_LIBRARY, tr!(MenuExportLibrary))?,
            &item(FIND_ORPHANS, tr!(MenuFindOrphans))?,
            &PredefinedMenuItem::separator(app)?,
            &item(BACKUP_SETTINGS, tr!(MenuBackupSettings))?,
            &item(BACKUP_NOW, tr!(MenuBackupNow))?,
            &MenuItem::with_id(
                app,
                BACKUP_STATUS,
                tr!(BackupStatusOff),
                false,
                None::<&str>,
            )?,
            &item(BACKUP_RESTORE, tr!(MenuBackupRestore))?,
        ],
    )
}

/// Aggiorna la riga di stato della copia di sicurezza nel menu Opzioni.
pub fn set_backup_status<R: Runtime>(app: &AppHandle<R>, text: &str) {
    let Some(menu) = app.menu() else {
        return;
    };
    let Ok(items) = menu.items() else {
        return;
    };
    for it in items {
        if let Some(sub) = it.as_submenu() {
            if let Some(tauri::menu::MenuItemKind::MenuItem(m)) = sub.get(BACKUP_STATUS) {
                let _ = m.set_text(text);
                return;
            }
        }
    }
}

fn about<R: Runtime>(app: &AppHandle<R>) -> AboutMetadata<'_> {
    let pkg = app.package_info();
    let config = app.config();
    AboutMetadata {
        name: Some(pkg.name.clone()),
        version: Some(pkg.version.to_string()),
        copyright: config.bundle.copyright.clone(),
        authors: config.bundle.publisher.clone().map(|p| vec![p]),
        ..Default::default()
    }
}

#[cfg(target_os = "macos")]
pub fn build<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Menu<R>> {
    let pkg = app.package_info();
    let sep = || PredefinedMenuItem::separator(app);

    let app_menu = Submenu::with_items(
        app,
        pkg.name.clone(),
        true,
        &[
            &PredefinedMenuItem::about(app, Some(tr!(MenuAbout)), Some(about(app)))?,
            &MenuItem::with_id(
                app,
                CHECK_UPDATES,
                tr!(MenuCheckUpdates),
                true,
                None::<&str>,
            )?,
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
        &[&PredefinedMenuItem::close_window(
            app,
            Some(tr!(MenuCloseWindow)),
        )?],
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
            &options_menu(app)?,
            &window_menu,
            &help_menu,
        ],
    )
}

/// Windows e Linux: la barra dei menu sta dentro la finestra. Niente menu
/// Modifica: copia e incolla nei campi di testo funzionano già da tastiera.
#[cfg(not(target_os = "macos"))]
pub fn build<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Menu<R>> {
    let file_menu = Submenu::with_items(
        app,
        tr!(MenuFile),
        true,
        &[&MenuItem::with_id(
            app,
            QUIT,
            tr!(MenuQuit),
            true,
            Some("CmdOrCtrl+Q"),
        )?],
    )?;
    let help_menu = Submenu::with_items(
        app,
        tr!(MenuHelp),
        true,
        &[
            &MenuItem::with_id(
                app,
                CHECK_UPDATES,
                tr!(MenuCheckUpdates),
                true,
                None::<&str>,
            )?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::about(app, Some(tr!(MenuAbout)), Some(about(app)))?,
        ],
    )?;
    Menu::with_items(app, &[&file_menu, &options_menu(app)?, &help_menu])
}

#[cfg(test)]
mod tests {
    use super::ACTIONS;

    /// Ogni voce del menu ha il suo gestore nell'interfaccia: una voce senza
    /// gestore non farebbe nulla, in silenzio.
    #[test]
    fn every_menu_action_has_a_handler() {
        let main = include_str!("../../src/main.ts");
        let start = main
            .find("MENU_ACTIONS")
            .expect("tabella MENU_ACTIONS in src/main.ts");
        let table = &main[start..];
        let table = &table[..table.find("};").expect("fine della tabella")];
        for id in ACTIONS {
            assert!(
                table.contains(&format!("\"{id}\":")),
                "manca il gestore di {id}"
            );
        }
    }
}
