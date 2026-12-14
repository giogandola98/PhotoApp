//! Translation of the user-facing texts produced in Rust (errors shown in
//! the UI, import phases, import log, native macOS menu).
//!
//! The language is chosen once at startup from the system preferences (see
//! `set_lang`); until then, and outside the app (CLI, tests), it is English.
//! Every key has a text for every language: the table rows are fixed-length
//! arrays, so a missing translation does not compile.
//!
//! ```ignore
//! tr!(NoLibraryOpen)                    // -> &'static str
//! tr!(EditorNotInstalled, editor = id)  // -> String, fills "{editor}"
//! ```

use std::fmt::{Display, Write as _};
use std::sync::atomic::{AtomicU8, Ordering};

/// Supported languages, in the order of the table columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Lang {
    En = 0,
    It,
    Fr,
    De,
    Es,
    Pt,
    Uk,
    Ru,
}

const LANGS: usize = 8;

impl Lang {
    pub const ALL: [Lang; LANGS] = [
        Lang::En,
        Lang::It,
        Lang::Fr,
        Lang::De,
        Lang::Es,
        Lang::Pt,
        Lang::Uk,
        Lang::Ru,
    ];

    /// ISO 639-1 code ("en", "it", …).
    pub fn code(self) -> &'static str {
        ["en", "it", "fr", "de", "es", "pt", "uk", "ru"][self as usize]
    }

    /// Language of a locale tag such as "it-IT", "pt_BR.UTF-8" or "uk": only
    /// the first subtag counts. `None` if it is not supported.
    pub fn from_tag(tag: &str) -> Option<Lang> {
        let primary = tag.split(['-', '_', '.', '@']).next()?.trim();
        Lang::ALL
            .into_iter()
            .find(|l| primary.eq_ignore_ascii_case(l.code()))
    }

    /// First supported language in a preference list (the preferred one
    /// first), as macOS itself does to choose the app's localization;
    /// English if none is supported.
    pub fn pick<S: AsRef<str>>(tags: impl IntoIterator<Item = S>) -> Lang {
        tags.into_iter()
            .find_map(|t| Lang::from_tag(t.as_ref()))
            .unwrap_or(Lang::En)
    }
}

static LANG: AtomicU8 = AtomicU8::new(Lang::En as u8);

/// Sets the language of the texts (once, at startup).
pub fn set_lang(lang: Lang) {
    LANG.store(lang as u8, Ordering::Relaxed);
}

/// Current language.
pub fn lang() -> Lang {
    Lang::ALL
        .get(LANG.load(Ordering::Relaxed) as usize)
        .copied()
        .unwrap_or(Lang::En)
}

/// Text of a key in the current language.
pub fn tr(key: Key) -> &'static str {
    tr_in(key, lang())
}

/// Text of a key in a given language.
pub fn tr_in(key: Key, lang: Lang) -> &'static str {
    TABLE[key as usize][lang as usize]
}

/// Text of a key with the `{name}` placeholders filled in.
pub fn fill(key: Key, args: &[(&str, &dyn Display)]) -> String {
    fill_template(tr(key), args)
}

fn fill_template(t: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut out = String::with_capacity(t.len() + 32);
    let mut rest = t;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find('}') else {
            out.push_str(&rest[i..]);
            return out;
        };
        let name = &after[..j];
        match args.iter().find(|(n, _)| *n == name) {
            Some((_, v)) => {
                let _ = write!(out, "{v}");
            }
            None => {
                out.push('{');
                out.push_str(name);
                out.push('}');
            }
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    out
}

/// Size for a message: "3.2 GB" / "850 MB" (with a decimal comma where
/// the language uses it).
pub fn fmt_bytes(n: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let (v, unit) = if n as f64 >= 1024.0 * MB {
        (n as f64 / (1024.0 * MB), Key::UnitGB)
    } else {
        (n as f64 / MB, Key::UnitMB)
    };
    let s = format!("{v:.1}");
    let s = if lang() == Lang::En {
        s
    } else {
        s.replace('.', ",")
    };
    format!("{s}\u{a0}{}", tr(unit))
}

/// `tr!(Key)` gives the text (`&'static str`); `tr!(Key, name = value, …)`
/// gives a `String` with the `{name}` placeholders filled in.
#[macro_export]
macro_rules! tr {
    ($key:ident) => {
        $crate::i18n::tr($crate::i18n::Key::$key)
    };
    ($key:ident, $($name:ident = $val:expr),+ $(,)?) => {
        $crate::i18n::fill(
            $crate::i18n::Key::$key,
            &[$((stringify!($name), &$val as &dyn ::std::fmt::Display)),+],
        )
    };
}

macro_rules! table {
    ($($key:ident => [$($text:expr),* $(,)?],)*) => {
        /// Translatable texts. Columns: en, it, fr, de, es, pt, uk, ru.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Key {
            $($key,)*
        }

        impl Key {
            pub const ALL: &'static [Key] = &[$(Key::$key,)*];
        }

        static TABLE: &[[&str; LANGS]] = &[$([$($text),*],)*];
    };
}

table! {
    // ---- macOS menu bar (AppKit's words in every language) ----
    MenuAbout => ["About PhotoApp", "Informazioni su PhotoApp", "À propos de PhotoApp", "Über PhotoApp", "Acerca de PhotoApp", "Sobre o PhotoApp", "Про PhotoApp", "О приложении PhotoApp"],
    MenuServices => ["Services", "Servizi", "Services", "Dienste", "Servicios", "Serviços", "Служби", "Службы"],
    MenuHide => ["Hide PhotoApp", "Nascondi PhotoApp", "Masquer PhotoApp", "PhotoApp ausblenden", "Ocultar PhotoApp", "Ocultar PhotoApp", "Сховати PhotoApp", "Скрыть PhotoApp"],
    MenuHideOthers => ["Hide Others", "Nascondi altre", "Masquer les autres", "Andere ausblenden", "Ocultar otras apps", "Ocultar Outros", "Сховати решту", "Скрыть остальные"],
    MenuShowAll => ["Show All", "Mostra tutte", "Tout afficher", "Alle einblenden", "Mostrar todo", "Mostrar Tudo", "Показати всі", "Показать все"],
    MenuQuit => ["Quit PhotoApp", "Esci da PhotoApp", "Quitter PhotoApp", "PhotoApp beenden", "Salir de PhotoApp", "Encerrar PhotoApp", "Завершити PhotoApp", "Завершить PhotoApp"],
    MenuFile => ["File", "File", "Fichier", "Ablage", "Archivo", "Arquivo", "Файл", "Файл"],
    MenuExportLibrary => ["Export Library…", "Esporta libreria…", "Exporter la photothèque…", "Mediathek exportieren …", "Exportar fototeca…", "Exportar Fototeca…", "Експортувати медіатеку…", "Экспортировать медиатеку…"],
    MenuCloseWindow => ["Close Window", "Chiudi finestra", "Fermer la fenêtre", "Fenster schließen", "Cerrar ventana", "Fechar Janela", "Закрити вікно", "Закрыть окно"],
    MenuEdit => ["Edit", "Modifica", "Édition", "Bearbeiten", "Edición", "Editar", "Редагування", "Правка"],
    MenuUndo => ["Undo", "Annulla", "Annuler", "Widerrufen", "Deshacer", "Desfazer", "Відмінити", "Отменить"],
    MenuRedo => ["Redo", "Ripeti", "Rétablir", "Wiederholen", "Rehacer", "Refazer", "Повторити", "Повторить"],
    MenuCut => ["Cut", "Taglia", "Couper", "Ausschneiden", "Cortar", "Cortar", "Вирізати", "Вырезать"],
    MenuCopy => ["Copy", "Copia", "Copier", "Kopieren", "Copiar", "Copiar", "Скопіювати", "Скопировать"],
    MenuPaste => ["Paste", "Incolla", "Coller", "Einsetzen", "Pegar", "Colar", "Вставити", "Вставить"],
    MenuSelectAll => ["Select All", "Seleziona tutto", "Tout sélectionner", "Alles auswählen", "Seleccionar todo", "Selecionar Tudo", "Вибрати все", "Выбрать все"],
    MenuView => ["View", "Vista", "Présentation", "Darstellung", "Visualización", "Visualizar", "Перегляд", "Вид"],
    MenuEnterFullScreen => ["Enter Full Screen", "Attiva modalità a tutto schermo", "Activer le mode plein écran", "Vollbildmodus", "Usar pantalla completa", "Entrar em Tela Cheia", "Увійти до повноекранного режиму", "Перейти в полноэкранный режим"],
    MenuWindow => ["Window", "Finestra", "Fenêtre", "Fenster", "Ventana", "Janela", "Вікно", "Окно"],
    MenuMinimize => ["Minimize", "Contrai", "Minimiser", "Minimieren", "Minimizar", "Minimizar", "Згорнути", "Убрать в\u{a0}Dock"],
    MenuZoom => ["Zoom", "Ridimensiona", "Réduire/agrandir", "Zoomen", "Zoom", "Zoom", "Масштаб", "Изменить масштаб"],
    MenuHelp => ["Help", "Aiuto", "Aide", "Hilfe", "Ayuda", "Ajuda", "Довідка", "Справка"],
    BackupVerifyFailed => ["The copy on the backup destination doesn’t match the original", "La copia sulla destinazione non corrisponde all’originale", "La copie sur la destination ne correspond pas à l’original", "Die Kopie am Sicherungsziel stimmt nicht mit dem Original überein", "La copia en el destino no coincide con el original", "A cópia no destino não corresponde ao original", "Копія в місці призначення не збігається з оригіналом", "Копия в месте назначения не совпадает с оригиналом"],
    MenuBackupSettings => ["Backup…", "Copia di sicurezza…", "Sauvegarde…", "Datensicherung …", "Copia de seguridad…", "Cópia de Segurança…", "Резервне копіювання…", "Резервное копирование…"],
    MenuBackupRestore => ["Restore from Backup…", "Ripristina da copia di sicurezza…", "Restaurer depuis une sauvegarde…", "Aus Datensicherung wiederherstellen …", "Restaurar desde copia de seguridad…", "Restaurar da Cópia de Segurança…", "Відновити з резервної копії…", "Восстановить из резервной копии…"],
    MenuBackupNow => ["Back Up Now", "Copia ora", "Sauvegarder maintenant", "Jetzt sichern", "Copiar ahora", "Copiar Agora", "Скопіювати зараз", "Скопировать сейчас"],
    BackupStatusOff => ["Backup: off", "Copia di sicurezza: non attiva", "Sauvegarde : désactivée", "Datensicherung: aus", "Copia de seguridad: desactivada", "Cópia de segurança: desativada", "Резервне копіювання: вимкнено", "Резервное копирование: выключено"],
    BackupStatusNever => ["Backup: not completed yet", "Copia di sicurezza: non ancora completata", "Sauvegarde : pas encore terminée", "Datensicherung: noch nicht abgeschlossen", "Copia de seguridad: aún no completada", "Cópia de segurança: ainda não concluída", "Резервне копіювання: ще не завершено", "Резервное копирование: ещё не завершено"],
    BackupStatusLast => ["Last backup: {when}", "Ultima copia: {when}", "Dernière sauvegarde : {when}", "Letzte Sicherung: {when}", "Última copia: {when}", "Última cópia: {when}", "Остання копія: {when}", "Последняя копия: {when}"],
    BackupDamaged => ["Backup: {count} damaged originals were not copied. Run Options → Verify Library Integrity.", "Copia di sicurezza: {count} originali rovinati non sono stati copiati. Esegui Opzioni → Verifica integrità della libreria.", "Sauvegarde : {count} originaux endommagés n’ont pas été copiés. Lancez Options → Vérifier l’intégrité de la photothèque.", "Datensicherung: {count} beschädigte Originale wurden nicht kopiert. Wähle Optionen → Integrität der Mediathek prüfen.", "Copia de seguridad: {count} originales dañados no se copiaron. Ejecuta Opciones → Verificar la integridad de la fototeca.", "Cópia de segurança: {count} originais danificados não foram copiados. Use Opções → Verificar Integridade da Fototeca.", "Резервне копіювання: {count} пошкоджених оригіналів не скопійовано. Виконайте Параметри → Перевірити цілісність медіатеки.", "Резервное копирование: {count} повреждённых оригиналов не скопировано. Выполните Параметры → Проверить целостность медиатеки."],
    BackupNoName => ["No free name for the backup folder", "Nessun nome libero per la cartella della copia", "Aucun nom libre pour le dossier de sauvegarde", "Kein freier Name für den Sicherungsordner", "No hay un nombre libre para la carpeta de la copia", "Nenhum nome livre para a pasta da cópia", "Немає вільної назви для папки копії", "Нет свободного имени для папки копии"],
    BackupNotAFolder => ["The destination isn’t a folder", "La destinazione non è una cartella", "La destination n’est pas un dossier", "Das Ziel ist kein Ordner", "El destino no es una carpeta", "O destino não é uma pasta", "Місце призначення не є папкою", "Место назначения не является папкой"],
    BackupInsideLibrary => ["The backup can’t go inside the library", "La copia non può stare dentro la libreria", "La sauvegarde ne peut pas se trouver dans la photothèque", "Die Sicherung darf nicht in der Mediathek liegen", "La copia no puede estar dentro de la fototeca", "A cópia não pode ficar dentro da fototeca", "Копія не може бути всередині медіатеки", "Копия не может находиться внутри медиатеки"],
    BackupMirrorIncomplete => ["This folder is a backup that was never finished: it has no catalog yet. Open the original library, or finish the backup first.", "Questa cartella è una copia di sicurezza mai finita: non ha ancora il catalogo. Apri la libreria originale, oppure finisci prima la copia.", "Ce dossier est une sauvegarde jamais terminée : il n’a pas encore de catalogue. Ouvrez la photothèque d’origine, ou terminez d’abord la sauvegarde.", "Dieser Ordner ist eine nie abgeschlossene Sicherung: Er hat noch keinen Katalog. Öffne die ursprüngliche Mediathek oder schließe zuerst die Sicherung ab.", "Esta carpeta es una copia de seguridad sin terminar: aún no tiene catálogo. Abre la fototeca original o termina antes la copia.", "Esta pasta é uma cópia de segurança nunca terminada: ainda não tem catálogo. Abra a fototeca original ou termine primeiro a cópia.", "Ця папка — незавершена резервна копія: у неї ще немає каталогу. Відкрийте оригінальну медіатеку або спершу завершіть копіювання.", "Эта папка — незавершённая резервная копия: у неё ещё нет каталога. Откройте исходную медиатеку или сначала завершите копирование."],
    BackupNoDestinations => ["No backup destination yet: add one in Options → Backup", "Nessuna destinazione per la copia: aggiungine una da Opzioni → Copia di sicurezza", "Aucune destination de sauvegarde : ajoutez-en une dans Options → Sauvegarde", "Noch kein Sicherungsziel: füge eines unter Optionen → Datensicherung hinzu", "Aún no hay destino para la copia: añade uno en Opciones → Copia de seguridad", "Ainda não há destino para a cópia: adicione um em Opções → Cópia de Segurança", "Ще немає місця для резервної копії: додайте його в Параметри → Резервне копіювання", "Ещё нет места для резервной копии: добавьте его в Параметры → Резервное копирование"],
    BackupPasswordShort => ["The password must be at least {count} characters long", "La password deve avere almeno {count} caratteri", "Le mot de passe doit comporter au moins {count} caractères", "Das Passwort muss mindestens {count} Zeichen lang sein", "La contraseña debe tener al menos {count} caracteres", "A senha deve ter pelo menos {count} caracteres", "Пароль має містити щонайменше {count} символів", "Пароль должен содержать не менее {count} символов"],
    BackupRecoveryHeader => ["PhotoApp – backup recovery key. Keep this file safe and private: with it (or with the password) the encrypted backup can be opened, also with the free “age” tool. Without both, the backup cannot be recovered.", "PhotoApp – chiave di recupero della copia di sicurezza. Conserva questo file al sicuro e in privato: con questa chiave (o con la password) la copia cifrata si apre, anche con il programma gratuito “age”. Senza entrambe la copia non si recupera.", "PhotoApp – clé de récupération de la sauvegarde. Conservez ce fichier en lieu sûr et en privé : avec cette clé (ou avec le mot de passe), la sauvegarde chiffrée peut être ouverte, y compris avec l’outil gratuit « age ». Sans les deux, la sauvegarde est irrécupérable.", "PhotoApp – Wiederherstellungsschlüssel der Datensicherung. Bewahre diese Datei sicher und privat auf: Mit diesem Schlüssel (oder dem Passwort) lässt sich die verschlüsselte Sicherung öffnen, auch mit dem kostenlosen Programm „age“. Ohne beide ist die Sicherung verloren.", "PhotoApp – clave de recuperación de la copia de seguridad. Guarda este archivo en un lugar seguro y privado: con esta clave (o con la contraseña) la copia cifrada se puede abrir, también con el programa gratuito «age». Sin ambas, la copia no se puede recuperar.", "PhotoApp – chave de recuperação da cópia de segurança. Guarde este arquivo em local seguro e privado: com esta chave (ou com a senha) a cópia criptografada pode ser aberta, também com o programa gratuito “age”. Sem as duas, a cópia não pode ser recuperada.", "PhotoApp – ключ відновлення резервної копії. Зберігайте цей файл у безпечному та приватному місці: з цим ключем (або з паролем) зашифровану копію можна відкрити, зокрема безкоштовною програмою «age». Без обох копію не відновити.", "PhotoApp – ключ восстановления резервной копии. Храните этот файл в надёжном и закрытом месте: с этим ключом (или с паролем) зашифрованную копию можно открыть, в том числе бесплатной программой «age». Без обоих копию не восстановить."],
    BackupRecoveryDestination => ["Destination", "Destinazione", "Destination", "Ziel", "Destino", "Destino", "Місце призначення", "Место назначения"],
    BackupRecoveryTitle => ["Save the backup recovery key", "Salva la chiave di recupero della copia", "Enregistrer la clé de récupération de la sauvegarde", "Wiederherstellungsschlüssel der Sicherung speichern", "Guardar la clave de recuperación de la copia", "Salvar a chave de recuperação da cópia", "Зберегти ключ відновлення копії", "Сохранить ключ восстановления копии"],
    BackupRecoveryNotSaved => ["Without saving the recovery key the encrypted backup is not created", "Senza salvare la chiave di recupero la copia cifrata non viene creata", "Sans enregistrer la clé de récupération, la sauvegarde chiffrée n’est pas créée", "Ohne gespeicherten Wiederherstellungsschlüssel wird die verschlüsselte Sicherung nicht angelegt", "Sin guardar la clave de recuperación no se crea la copia cifrada", "Sem salvar a chave de recuperação a cópia criptografada não é criada", "Без збереження ключа відновлення зашифровану копію не буде створено", "Без сохранения ключа восстановления зашифрованная копия не будет создана"],
    BackupKeychainUnavailable => ["The system keychain is not available: the backup password cannot be stored safely", "Il portachiavi del sistema non è disponibile: la password della copia non si può conservare in modo sicuro", "Le trousseau du système n’est pas disponible : le mot de passe de la sauvegarde ne peut pas être conservé en sécurité", "Der Schlüsselbund des Systems ist nicht verfügbar: Das Passwort der Sicherung kann nicht sicher gespeichert werden", "El llavero del sistema no está disponible: la contraseña de la copia no se puede guardar de forma segura", "O chaveiro do sistema não está disponível: a senha da cópia não pode ser guardada com segurança", "Системне сховище ключів недоступне: пароль копії не можна зберегти безпечно", "Системное хранилище ключей недоступно: пароль копии нельзя сохранить безопасно"],
    EnhanceBusy => ["Automatic enhancement is already running", "Un miglioramento automatico è già in corso", "Une amélioration automatique est déjà en cours", "Eine automatische Verbesserung läuft bereits", "Ya hay una mejora automática en curso", "Já há uma melhoria automática em andamento", "Автоматичне покращення вже триває", "Автоматическое улучшение уже выполняется"],
    RestoreBusy => ["A restore is already in progress", "Un ripristino è già in corso", "Une restauration est déjà en cours", "Eine Wiederherstellung läuft bereits", "Ya hay una restauración en curso", "Já há uma restauração em andamento", "Відновлення вже триває", "Восстановление уже выполняется"],
    BackupS3NeedsHttps => ["The S3 address must start with https:// (http only for a server on the local network, with the option turned on)", "L’indirizzo S3 deve cominciare con https:// (http solo per un server nella rete locale, con l’opzione attiva)", "L’adresse S3 doit commencer par https:// (http uniquement pour un serveur du réseau local, avec l’option activée)", "Die S3-Adresse muss mit https:// beginnen (http nur für einen Server im lokalen Netzwerk, mit aktivierter Option)", "La dirección S3 debe empezar por https:// (http solo para un servidor de la red local, con la opción activada)", "O endereço S3 deve começar com https:// (http apenas para um servidor na rede local, com a opção ativada)", "Адреса S3 має починатися з https:// (http лише для сервера в локальній мережі, з увімкненим параметром)", "Адрес S3 должен начинаться с https:// (http только для сервера в локальной сети, с включённым параметром)"],
    BackupRecoveryUnreadable => ["The recovery key file cannot be read", "Il file della chiave di recupero non si legge", "Le fichier de clé de récupération est illisible", "Die Datei mit dem Wiederherstellungsschlüssel ist nicht lesbar", "No se puede leer el archivo de la clave de recuperación", "Não é possível ler o arquivo da chave de recuperação", "Не вдається прочитати файл ключа відновлення", "Не удаётся прочитать файл ключа восстановления"],
    BackupS3Missing => ["S3 settings missing", "Impostazioni S3 mancanti", "Paramètres S3 manquants", "S3-Einstellungen fehlen", "Faltan los ajustes de S3", "Faltam as configurações S3", "Бракує налаштувань S3", "Нет настроек S3"],
    BackupDestinationGone => ["This destination no longer exists", "Questa destinazione non esiste più", "Cette destination n’existe plus", "Dieses Ziel existiert nicht mehr", "Este destino ya no existe", "Este destino já não existe", "Цього місця призначення більше немає", "Этого места назначения больше нет"],
    RestoreNotOpen => ["The backup is no longer open: start the restore again", "La copia di sicurezza non è più aperta: ricomincia il ripristino", "La sauvegarde n’est plus ouverte : recommencez la restauration", "Die Sicherung ist nicht mehr geöffnet: Starte die Wiederherstellung erneut", "La copia de seguridad ya no está abierta: vuelve a empezar la restauración", "A cópia de segurança já não está aberta: recomece o restauro", "Резервна копія більше не відкрита: почніть відновлення знову", "Резервная копия больше не открыта: начните восстановление заново"],
    BackgroundBusy => ["Background work is still stopping: try again in a moment", "Le attività in sottofondo si stanno ancora fermando: riprova tra un momento", "Les tâches en arrière-plan sont encore en cours d’arrêt : réessayez dans un instant", "Hintergrundaufgaben werden noch beendet: gleich noch einmal versuchen", "Las tareas en segundo plano aún se están deteniendo: inténtalo de nuevo en un momento", "As tarefas em segundo plano ainda estão parando: tente novamente em instantes", "Фонові завдання ще зупиняються: спробуйте ще раз за мить", "Фоновые задачи ещё останавливаются: попробуйте снова через мгновение"],
    GeocodeBusy => ["Too many searches in a row: wait a moment", "Troppe ricerche di seguito: attendi un momento", "Trop de recherches d’affilée : patientez un instant", "Zu viele Suchen hintereinander: kurz warten", "Demasiadas búsquedas seguidas: espera un momento", "Muitas buscas seguidas: aguarde um momento", "Забагато пошуків поспіль: зачекайте трохи", "Слишком много поисков подряд: подождите немного"],
    GeocodeBadAnswer => ["The search service gave an unexpected answer", "Il servizio di ricerca ha dato una risposta inattesa", "Le service de recherche a donné une réponse inattendue", "Der Suchdienst hat unerwartet geantwortet", "El servicio de búsqueda dio una respuesta inesperada", "O serviço de busca deu uma resposta inesperada", "Сервіс пошуку дав неочікувану відповідь", "Сервис поиска дал неожиданный ответ"],
    MenuOptions => ["Options", "Opzioni", "Options", "Optionen", "Opciones", "Opções", "Параметри", "Параметры"],
    MenuVerify => ["Verify Library Integrity…", "Verifica integrità della libreria…", "Vérifier l’intégrité de la photothèque…", "Integrität der Mediathek prüfen …", "Verificar la integridad de la fototeca…", "Verificar Integridade da Fototeca…", "Перевірити цілісність медіатеки…", "Проверить целостность медиатеки…"],
    MenuCatalogBackups => ["Catalog Backups…", "Backup del catalogo…", "Sauvegardes du catalogue…", "Katalog-Backups …", "Copias de seguridad del catálogo…", "Backups do Catálogo…", "Резервні копії каталогу…", "Резервные копии каталога…"],
    MenuFindOrphans => ["Find Originals Not in the Catalog…", "Cerca originali non collegati…", "Rechercher les originaux hors catalogue…", "Originale außerhalb des Katalogs suchen …", "Buscar originales fuera del catálogo…", "Buscar Originais Fora do Catálogo…", "Знайти оригінали поза каталогом…", "Найти оригиналы вне каталога…"],
    MenuCheckUpdates => ["Check for Updates…", "Cerca aggiornamenti…", "Rechercher les mises à jour…", "Nach Updates suchen …", "Buscar actualizaciones…", "Buscar Atualizações…", "Перевірити оновлення…", "Проверить обновления…"],

    // ---- App (src-tauri) ----
    NoLibraryOpen => ["No library is open", "Nessuna libreria aperta", "Aucune photothèque ouverte", "Keine Mediathek geöffnet", "No hay ninguna fototeca abierta", "Nenhuma fototeca aberta", "Жодну медіатеку не відкрито", "Медиатека не открыта"],
    NotALibrary => [
        "“{path}” is not a PhotoApp library. To create a new one, use “Create Library”.",
        "«{path}» non è una libreria PhotoApp. Per crearne una nuova usa «Crea libreria».",
        "« {path} » n’est pas une photothèque PhotoApp. Pour en créer une, utilisez « Créer la photothèque ».",
        "„{path}“ ist keine PhotoApp-Mediathek. Verwende „Mediathek erstellen“, um eine neue anzulegen.",
        "«{path}» no es una fototeca de PhotoApp. Para crear una nueva, usa «Crear fototeca».",
        "“{path}” não é uma fototeca do PhotoApp. Para criar uma nova, use “Criar Fototeca”.",
        "«{path}» — не медіатека PhotoApp. Щоб створити нову, скористайтеся «Створити медіатеку».",
        "«{path}» не является медиатекой PhotoApp. Чтобы создать новую, используйте «Создать медиатеку».",
    ],
    WaitImportRestore => [
        "Wait for the import to finish before restoring a backup",
        "Attendi la fine dell'import prima di ripristinare un backup",
        "Attendez la fin de l’importation avant de restaurer une sauvegarde",
        "Warte, bis der Import abgeschlossen ist, bevor du ein Backup wiederherstellst",
        "Espera a que termine la importación antes de restaurar una copia de seguridad",
        "Aguarde o fim da importação antes de restaurar um backup",
        "Дочекайтеся завершення імпорту, перш ніж відновлювати резервну копію",
        "Дождитесь окончания импорта, прежде чем восстанавливать резервную копию",
    ],
    WaitImport => ["Wait for the import to finish", "Attendi la fine dell'import", "Attendez la fin de l’importation", "Warte, bis der Import abgeschlossen ist", "Espera a que termine la importación", "Aguarde o fim da importação", "Дочекайтеся завершення імпорту", "Дождитесь окончания импорта"],
    ImportRunning => ["An import is already in progress", "Un import è già in corso", "Une importation est déjà en cours", "Es läuft bereits ein Import", "Ya hay una importación en curso", "Já há uma importação em andamento", "Імпорт уже триває", "Импорт уже выполняется"],
    AppleLibraryNotFound => ["Apple Photos library not found", "Libreria Apple Foto non trovata", "Photothèque de Photos d’Apple introuvable", "Mediathek von Apple Fotos nicht gefunden", "No se ha encontrado la fototeca de Fotos de Apple", "Fototeca do app Fotos da Apple não encontrada", "Медіатеку Фото Apple не знайдено", "Медиатека Apple «Фото» не найдена"],
    PathNotAllowed => ["path not allowed", "percorso non consentito", "chemin non autorisé", "Pfad nicht zulässig", "ruta no permitida", "caminho não permitido", "недозволений шлях", "путь не разрешен"],
    NoUpdate => ["no update available", "nessun aggiornamento disponibile", "aucune mise à jour disponible", "kein Update verfügbar", "no hay ninguna actualización disponible", "nenhuma atualização disponível", "немає доступних оновлень", "нет доступных обновлений"],
    InternalError => ["internal error", "errore interno", "erreur interne", "interner Fehler", "error interno", "erro interno", "внутрішня помилка", "внутренняя ошибка"],
    BadRequest => ["invalid request", "richiesta non valida", "requête non valide", "ungültige Anfrage", "solicitud no válida", "solicitação inválida", "недійсний запит", "недопустимый запрос"],
    UnknownResource => ["unknown", "sconosciuto", "inconnu", "unbekannt", "desconocido", "desconhecido", "невідомо", "неизвестно"],
    WorkingCopyMismatch => ["the working copy doesn’t match the original", "copia di lavoro non corrispondente all'originale", "la copie de travail ne correspond pas à l’original", "die Arbeitskopie stimmt nicht mit dem Original überein", "la copia de trabajo no coincide con el original", "a cópia de trabalho não corresponde ao original", "робоча копія не збігається з оригіналом", "рабочая копия не совпадает с оригиналом"],
    EditorNotInstalled => ["{editor} is not installed", "{editor} non è installato", "{editor} n’est pas installé", "{editor} ist nicht installiert", "{editor} no está instalado", "{editor} não está instalado", "{editor} не встановлено", "{editor} не установлен"],
    DownloadInvalid => ["{name}: the downloaded file is invalid", "{name}: file scaricato non valido", "{name} : le fichier téléchargé n’est pas valide", "{name}: Die geladene Datei ist ungültig", "{name}: el archivo descargado no es válido", "{name}: o arquivo baixado é inválido", "{name}: завантажений файл недійсний", "{name}: загруженный файл поврежден"],
    ModelDownloadFailed => [
        "Couldn’t download the models ({err}). Check your connection and try again.",
        "Download dei modelli non riuscito ({err}). Controlla la connessione e riprova.",
        "Impossible de télécharger les modèles ({err}). Vérifiez votre connexion et réessayez.",
        "Die Modelle konnten nicht geladen werden ({err}). Überprüfe deine Verbindung und versuche es erneut.",
        "No se han podido descargar los modelos ({err}). Comprueba la conexión e inténtalo de nuevo.",
        "Não foi possível baixar os modelos ({err}). Verifique a conexão e tente novamente.",
        "Не вдалося завантажити моделі ({err}). Перевірте з’єднання і спробуйте ще раз.",
        "Не удалось загрузить модели ({err}). Проверьте подключение и повторите попытку.",
    ],
    RebuildRunning => ["The library is already being checked", "La verifica della libreria è già in corso", "La vérification de la photothèque est déjà en cours", "Die Mediathek wird bereits überprüft", "La fototeca ya se está verificando", "A fototeca já está sendo verificada", "Перевірка медіатеки вже триває", "Проверка медиатеки уже выполняется"],
    LibraryBusy => [
        "Wait for the import, check or export in progress to finish",
        "Attendi la fine dell'import, della verifica o dell'export in corso",
        "Attendez la fin de l’importation, de la vérification ou de l’exportation en cours",
        "Warte, bis der laufende Import, die Überprüfung oder der Export abgeschlossen ist",
        "Espera a que termine la importación, la verificación o la exportación en curso",
        "Aguarde o fim da importação, verificação ou exportação em andamento",
        "Дочекайтеся завершення поточного імпорту, перевірки або експорту",
        "Дождитесь окончания текущего импорта, проверки или экспорта",
    ],
    LockFileNotAFile => [
        "The library's lock file (library.lock) is not a regular file: remove it and try again",
        "Il file di blocco della libreria (library.lock) non è un file normale: toglilo e riprova",
        "Le fichier de verrouillage de la bibliothèque (library.lock) n’est pas un fichier ordinaire : supprimez-le et réessayez",
        "Die Sperrdatei der Mediathek (library.lock) ist keine normale Datei: Entferne sie und versuche es erneut",
        "El archivo de bloqueo de la biblioteca (library.lock) no es un archivo normal: elimínalo y vuelve a intentarlo",
        "O arquivo de bloqueio da biblioteca (library.lock) não é um arquivo comum: remova-o e tente novamente",
        "Файл блокування бібліотеки (library.lock) не є звичайним файлом: видаліть його й спробуйте ще раз",
        "Файл блокировки библиотеки (library.lock) не является обычным файлом: удалите его и попробуйте снова",
    ],
    ExportRunning => ["An export is already in progress", "Un export è già in corso", "Une exportation est déjà en cours", "Es läuft bereits ein Export", "Ya hay una exportación en curso", "Já há uma exportação em andamento", "Експорт уже триває", "Экспорт уже выполняется"],
    ModelTooLarge => ["{name}: the downloaded file is too large", "{name}: il file scaricato è troppo grande", "{name} : le fichier téléchargé est trop volumineux", "{name}: Die geladene Datei ist zu groß", "{name}: el archivo descargado es demasiado grande", "{name}: o arquivo baixado é grande demais", "{name}: завантажений файл завеликий", "{name}: загруженный файл слишком большой"],
    FaceModelsMissing => ["face models are missing", "modelli dei volti mancanti", "modèles de visages manquants", "Gesichtsmodelle fehlen", "faltan los modelos de caras", "modelos de rostos ausentes", "відсутні моделі облич", "отсутствуют модели лиц"],

    // ---- Engine (photocore) ----
    RestoreNotCompleted => [
        "The backup was not restored and the current catalog is unchanged. Close other programs that may be using the library folder (antivirus, backup or sync tools) and try again",
        "Il backup non è stato ripristinato e il catalogo attuale non è cambiato. Chiudi gli altri programmi che potrebbero usare la cartella della libreria (antivirus, backup o sincronizzazione) e riprova",
        "La sauvegarde n’a pas été restaurée et le catalogue actuel est inchangé. Fermez les autres programmes qui pourraient utiliser le dossier de la photothèque (antivirus, sauvegarde ou synchronisation) et réessayez",
        "Das Backup wurde nicht wiederhergestellt, der aktuelle Katalog ist unverändert. Schließe andere Programme, die den Mediathek-Ordner verwenden könnten (Virenschutz, Backup oder Synchronisierung), und versuche es erneut",
        "La copia de seguridad no se ha restaurado y el catálogo actual no ha cambiado. Cierra otros programas que puedan estar usando la carpeta de la fototeca (antivirus, copias de seguridad o sincronización) e inténtalo de nuevo",
        "O backup não foi restaurado e o catálogo atual não foi alterado. Feche outros programas que possam estar usando a pasta da fototeca (antivírus, backup ou sincronização) e tente novamente",
        "Резервну копію не відновлено, поточний каталог не змінено. Закрийте інші програми, які можуть використовувати папку медіатеки (антивірус, резервне копіювання чи синхронізація), і спробуйте ще раз",
        "Резервная копия не восстановлена, текущий каталог не изменен. Закройте другие программы, которые могут использовать папку медиатеки (антивирус, резервное копирование или синхронизация), и повторите попытку",
    ],
    InvalidPath => ["invalid path", "percorso non valido", "chemin non valide", "ungültiger Pfad", "ruta no válida", "caminho inválido", "недійсний шлях", "недопустимый путь"],
    CannotRead => ["can’t read {path}", "impossibile leggere {path}", "impossible de lire {path}", "{path} kann nicht gelesen werden", "no se puede leer {path}", "não é possível ler {path}", "не вдається прочитати {path}", "не удается прочитать {path}"],
    ApplePhotosSchema => ["unrecognized Photos.sqlite schema (ZASSET missing)", "schema di Photos.sqlite non riconosciuto (manca ZASSET)", "schéma de Photos.sqlite non reconnu (ZASSET manquant)", "Schema von Photos.sqlite nicht erkannt (ZASSET fehlt)", "esquema de Photos.sqlite no reconocido (falta ZASSET)", "esquema do Photos.sqlite não reconhecido (falta ZASSET)", "схему Photos.sqlite не розпізнано (немає ZASSET)", "схема Photos.sqlite не распознана (нет ZASSET)"],
    AppleQueryAssets => ["reading Apple Photos items", "query asset Apple Foto", "lecture des éléments de Photos d’Apple", "Lesen der Objekte von Apple Fotos", "lectura de los elementos de Fotos de Apple", "leitura dos itens do Fotos da Apple", "читання об’єктів Фото Apple", "чтение объектов Apple «Фото»"],
    OpeningPhotosDb => ["opening Photos.sqlite", "apertura Photos.sqlite", "ouverture de Photos.sqlite", "Öffnen von Photos.sqlite", "apertura de Photos.sqlite", "abertura do Photos.sqlite", "відкриття Photos.sqlite", "открытие Photos.sqlite"],
    ApplePhotosNoAccess => [
        "{path} not found. On macOS, give PhotoApp “Full Disk Access” (System Settings → Privacy & Security).",
        "{path} non trovato. Su macOS concedi a PhotoApp l'«Accesso completo al disco» (Impostazioni di Sistema → Privacy e sicurezza).",
        "{path} introuvable. Sur macOS, accordez à PhotoApp l’« Accès complet au disque » (Réglages Système → Confidentialité et sécurité).",
        "{path} nicht gefunden. Erlaube PhotoApp unter macOS den „Festplattenvollzugriff“ (Systemeinstellungen → Datenschutz & Sicherheit).",
        "No se ha encontrado {path}. En macOS, concede a PhotoApp el «Acceso total al disco» (Ajustes del Sistema → Privacidad y seguridad).",
        "{path} não encontrado. No macOS, conceda ao PhotoApp “Acesso Total ao Disco” (Ajustes do Sistema → Privacidade e Segurança).",
        "{path} не знайдено. У macOS надайте PhotoApp «Повний доступ до диска» (Системні параметри → Приватність і безпека).",
        "{path} не найден. В macOS предоставьте PhotoApp «Полный доступ к диску» (Системные настройки → Конфиденциальность и безопасность).",
    ],
    PhaseReadingApple => ["Reading the Apple Photos library", "Lettura catalogo Apple Foto", "Lecture de la photothèque Photos d’Apple", "Mediathek von Apple Fotos wird gelesen", "Leyendo la fototeca de Fotos de Apple", "Lendo a fototeca do Fotos da Apple", "Читання медіатеки Фото Apple", "Чтение медиатеки Apple «Фото»"],
    PhaseScanning => ["Scanning", "Scansione", "Analyse", "Ordner wird durchsucht", "Analizando", "Analisando", "Сканування", "Сканирование"],
    PhaseImporting => ["Importing", "Importazione", "Importation", "Importieren", "Importando", "Importando", "Імпорт", "Импорт"],
    PhaseVerifying => ["Verifying", "Verifica", "Vérification", "Überprüfen", "Verificando", "Verificando", "Перевірка", "Проверка"],
    ImportVerifyFailed => [
        "{name}: the copy in the library doesn’t match the imported file (the catalog backup made before the import has been kept)",
        "{name}: la copia nella libreria non corrisponde al file importato (il backup del catalogo fatto prima dell'import è stato conservato)",
        "{name} : la copie dans la photothèque ne correspond pas au fichier importé (la sauvegarde du catalogue faite avant l’importation a été conservée)",
        "{name}: Die Kopie in der Mediathek stimmt nicht mit der importierten Datei überein (das vor dem Import erstellte Katalog-Backup wurde behalten)",
        "{name}: la copia de la fototeca no coincide con el archivo importado (se ha conservado la copia de seguridad del catálogo hecha antes de la importación)",
        "{name}: a cópia na fototeca não corresponde ao arquivo importado (o backup do catálogo feito antes da importação foi mantido)",
        "{name}: копія в медіатеці не збігається з імпортованим файлом (резервну копію каталогу, зроблену перед імпортом, збережено)",
        "{name}: копия в медиатеке не совпадает с импортированным файлом (резервная копия каталога, сделанная перед импортом, сохранена)",
    ],
    ImportVerifyRemoved => [
        "{name}: the copy written to the library was damaged and the original file could no longer be read ({reason}), so it was not imported. Import it again.",
        "{name}: la copia scritta nella libreria era danneggiata e il file di origine non era più leggibile ({reason}), quindi non è stato importato. Importalo di nuovo.",
        "{name} : la copie écrite dans la photothèque était endommagée et le fichier d’origine n’était plus lisible ({reason}) ; il n’a donc pas été importé. Importez-le à nouveau.",
        "{name}: Die in die Mediathek geschriebene Kopie war beschädigt und die Originaldatei war nicht mehr lesbar ({reason}), daher wurde sie nicht importiert. Importiere sie erneut.",
        "{name}: la copia escrita en la fototeca estaba dañada y el archivo de origen ya no se podía leer ({reason}), por lo que no se ha importado. Vuelve a importarlo.",
        "{name}: a cópia gravada na fototeca estava danificada e o arquivo de origem não pôde mais ser lido ({reason}), por isso não foi importado. Importe-o novamente.",
        "{name}: копія, записана в медіатеку, була пошкоджена, а вихідний файл уже не читався ({reason}), тому його не імпортовано. Імпортуйте його ще раз.",
        "{name}: копия, записанная в медиатеку, была повреждена, а исходный файл больше не читался ({reason}), поэтому он не импортирован. Импортируйте его снова.",
    ],
    OrphanUnrecognized => [
        "{name}: file type not recognized, left in the library folder",
        "{name}: tipo di file non riconosciuto, lasciato nella cartella della libreria",
        "{name} : type de fichier non reconnu, laissé dans le dossier de la photothèque",
        "{name}: Dateityp nicht erkannt, im Mediathek-Ordner belassen",
        "{name}: tipo de archivo no reconocido, se ha dejado en la carpeta de la fototeca",
        "{name}: tipo de arquivo não reconhecido, mantido na pasta da fototeca",
        "{name}: тип файлу не розпізнано, його залишено в папці медіатеки",
        "{name}: тип файла не распознан, он оставлен в папке медиатеки",
    ],
    PhaseDone => ["Done", "Completato", "Terminé", "Fertig", "Completado", "Concluído", "Завершено", "Завершено"],
    LogSourceApple => ["Apple Photos: {path}", "Apple Foto: {path}", "Photos d’Apple : {path}", "Apple Fotos: {path}", "Fotos de Apple: {path}", "Fotos da Apple: {path}", "Фото Apple: {path}", "Apple «Фото»: {path}"],
    // chrono format of the date in the import log.
    LogDateFormat => ["%Y-%m-%d %H:%M", "%d/%m/%Y %H:%M", "%d/%m/%Y %H:%M", "%d.%m.%Y %H:%M", "%d/%m/%Y %H:%M", "%d/%m/%Y %H:%M", "%d.%m.%Y %H:%M", "%d.%m.%Y %H:%M"],
    LogHeader => [
        "PhotoApp {version} — import of {date}\nSource: {source}\nNew: {imported}  Already in library: {duplicates}  Restored from the trash: {restored}  Previously deleted: {skipped}  Errors: {failed}  Repaired: {repaired}\n\n",
        "PhotoApp {version} — import del {date}\nSorgente: {source}\nNuovi: {imported}  Già presenti: {duplicates}  Ripristinati dal cestino: {restored}  Eliminati in passato: {skipped}  Errori: {failed}  Riparati: {repaired}\n\n",
        "PhotoApp {version} — importation du {date}\nSource : {source}\nNouveaux : {imported}  Déjà présents : {duplicates}  Récupérés de la corbeille : {restored}  Supprimés auparavant : {skipped}  Erreurs : {failed}  Réparés : {repaired}\n\n",
        "PhotoApp {version} — Import vom {date}\nQuelle: {source}\nNeu: {imported}  Bereits vorhanden: {duplicates}  Aus dem Papierkorb wiederhergestellt: {restored}  Früher gelöscht: {skipped}  Fehler: {failed}  Repariert: {repaired}\n\n",
        "PhotoApp {version} — importación del {date}\nOrigen: {source}\nNuevos: {imported}  Ya presentes: {duplicates}  Recuperados de la papelera: {restored}  Eliminados anteriormente: {skipped}  Errores: {failed}  Reparados: {repaired}\n\n",
        "PhotoApp {version} — importação de {date}\nOrigem: {source}\nNovos: {imported}  Já presentes: {duplicates}  Recuperados do lixo: {restored}  Apagados anteriormente: {skipped}  Erros: {failed}  Reparados: {repaired}\n\n",
        "PhotoApp {version} — імпорт від {date}\nДжерело: {source}\nНові: {imported}  Уже є: {duplicates}  Відновлені з кошика: {restored}  Видалені раніше: {skipped}  Помилки: {failed}  Відновлені: {repaired}\n\n",
        "PhotoApp {version} — импорт от {date}\nИсточник: {source}\nНовые: {imported}  Уже есть: {duplicates}  Восстановлены из корзины: {restored}  Удалены ранее: {skipped}  Ошибки: {failed}  Восстановлены: {repaired}\n\n",
    ],
    UnsupportedFormat => ["unsupported format", "formato non supportato", "format non pris en charge", "nicht unterstütztes Format", "formato no compatible", "formato não suportado", "непідтримуваний формат", "неподдерживаемый формат"],
    LibraryTooNew => [
        "this library was created with a newer version of PhotoApp: update the app to open it",
        "questa libreria è stata creata con una versione più recente di PhotoApp: aggiorna l'app per aprirla",
        "cette photothèque a été créée avec une version plus récente de PhotoApp : mettez l’app à jour pour l’ouvrir",
        "diese Mediathek wurde mit einer neueren Version von PhotoApp erstellt: Aktualisiere die App, um sie zu öffnen",
        "esta fototeca se creó con una versión más reciente de PhotoApp: actualiza la app para abrirla",
        "esta fototeca foi criada com uma versão mais recente do PhotoApp: atualize o app para abri-la",
        "цю медіатеку створено новішою версією PhotoApp: оновіть програму, щоб відкрити її",
        "эта медиатека создана в более новой версии PhotoApp: обновите приложение, чтобы открыть ее",
    ],
    CannotMoveHere => ["it can’t be moved here", "non si può spostare qui", "impossible de déplacer ici", "kann nicht hierher bewegt werden", "no se puede mover aquí", "não é possível mover para cá", "сюди не можна перемістити", "сюда нельзя переместить"],
    EmptyName => ["empty name", "nome vuoto", "nom vide", "leerer Name", "nombre vacío", "nome vazio", "порожнє ім’я", "пустое имя"],
    // Folder created by an export by album, for items in no album.
    NoAlbumFolder => ["No Album", "Senza album", "Sans album", "Ohne Album", "Sin álbum", "Sem Álbum", "Без альбому", "Без альбома"],
    UnknownCodec => ["unknown codec: {codec}", "codec sconosciuto: {codec}", "codec inconnu : {codec}", "unbekannter Codec: {codec}", "códec desconocido: {codec}", "codec desconhecido: {codec}", "невідомий кодек: {codec}", "неизвестный кодек: {codec}"],
    JxlNoReconstruction => ["the JPEG XL file has no JPEG reconstruction data", "il file JPEG XL non contiene i dati di ricostruzione JPEG", "le fichier JPEG XL ne contient pas les données de reconstruction JPEG", "die JPEG-XL-Datei enthält keine JPEG-Rekonstruktionsdaten", "el archivo JPEG XL no contiene los datos de reconstrucción JPEG", "o arquivo JPEG XL não contém os dados de reconstrução JPEG", "файл JPEG XL не містить даних для відновлення JPEG", "файл JPEG XL не содержит данных для восстановления JPEG"],
    NoConverter => ["no converter available for {path}", "nessun convertitore disponibile per {path}", "aucun convertisseur disponible pour {path}", "kein Konverter für {path} verfügbar", "no hay ningún conversor disponible para {path}", "nenhum conversor disponível para {path}", "немає конвертера для {path}", "нет конвертера для {path}"],
    QuickLookFailed => ["Quick Look produced no thumbnail for {path}", "Quick Look non ha prodotto una miniatura per {path}", "Coup d’œil n’a produit aucune vignette pour {path}", "Übersicht hat keine Miniatur für {path} erzeugt", "Vista Rápida no ha generado ninguna miniatura para {path}", "A Visualização Rápida não gerou uma miniatura para {path}", "Швидкий перегляд не створив мініатюру для {path}", "Быстрый просмотр не создал миниатюру для {path}"],
    HeicColorSpace => ["heic: unsupported color space {cs}", "heic: spazio colore {cs} non gestito", "heic : espace colorimétrique {cs} non pris en charge", "heic: Farbraum {cs} nicht unterstützt", "heic: espacio de color {cs} no compatible", "heic: espaço de cor {cs} não suportado", "heic: непідтримуваний колірний простір {cs}", "heic: неподдерживаемое цветовое пространство {cs}"],
    HeicNoWidth => ["heic: width", "heic: larghezza", "heic : largeur", "heic: Breite", "heic: anchura", "heic: largura", "heic: ширина", "heic: ширина"],
    HeicNoHeight => ["heic: height", "heic: altezza", "heic : hauteur", "heic: Höhe", "heic: altura", "heic: altura", "heic: висота", "heic: высота"],
    HeicNoColorSpace => ["heic: color space", "heic: spazio colore", "heic : espace colorimétrique", "heic: Farbraum", "heic: espacio de color", "heic: espaço de cor", "heic: колірний простір", "heic: цветовое пространство"],
    DevelopEmpty => ["develop: empty image", "develop: immagine vuota", "développement : image vide", "Entwicklung: leeres Bild", "revelado: imagen vacía", "revelação: imagem vazia", "проявлення: порожнє зображення", "проявка: пустое изображение"],
    OpeningCatalog => ["opening the catalog", "apertura catalogo", "ouverture du catalogue", "Öffnen des Katalogs", "apertura del catálogo", "abertura do catálogo", "відкриття каталогу", "открытие каталога"],
    InvalidBackup => ["invalid backup", "backup non valido", "sauvegarde non valide", "ungültiges Backup", "copia de seguridad no válida", "backup inválido", "недійсна резервна копія", "недопустимая резервная копия"],
    BackupNotFound => ["backup “{name}” not found", "backup «{name}» non trovato", "sauvegarde « {name} » introuvable", "Backup „{name}“ nicht gefunden", "copia de seguridad «{name}» no encontrada", "backup “{name}” não encontrado", "резервну копію «{name}» не знайдено", "резервная копия «{name}» не найдена"],
    BackupNotCatalog => ["the backup is not a valid catalog", "il backup non è un catalogo valido", "la sauvegarde n’est pas un catalogue valide", "das Backup ist kein gültiger Katalog", "la copia de seguridad no es un catálogo válido", "o backup não é um catálogo válido", "резервна копія не є дійсним каталогом", "резервная копия не является допустимым каталогом"],
    AdjustmentsUnreadable => ["the saved adjustments can’t be read: they were left as they are", "le regolazioni salvate non si leggono: sono rimaste com’erano", "les réglages enregistrés sont illisibles : ils ont été laissés tels quels", "die gespeicherten Anpassungen sind nicht lesbar: sie bleiben unverändert", "los ajustes guardados no se pueden leer: se han dejado como estaban", "os ajustes salvos não podem ser lidos: foram mantidos como estavam", "збережені налаштування не читаються: їх залишено як були", "сохранённые настройки не читаются: они оставлены как были"],
    AutoNotMeasurable => ["there is nothing in the photo to measure", "nella foto non c’è niente da misurare", "il n’y a rien à mesurer dans la photo", "im Foto gibt es nichts zu messen", "no hay nada que medir en la foto", "não há nada para medir na foto", "у фото немає чого вимірювати", "на фото нечего измерять"],
    AdjustmentsBusy => ["the adjustments kept changing during the calculation: try again", "le regolazioni cambiavano durante il calcolo: riprova", "les réglages changeaient pendant le calcul : réessayez", "die Anpassungen haben sich während der Berechnung geändert: erneut versuchen", "los ajustes cambiaban durante el cálculo: inténtalo de nuevo", "os ajustes mudavam durante o cálculo: tente novamente", "налаштування змінювалися під час обчислення: спробуйте ще раз", "настройки менялись во время вычисления: попробуйте ещё раз"],
    AutoNotForVideo => ["automatic enhancement is for photos, not videos", "il miglioramento automatico è per le foto, non per i video", "l’amélioration automatique concerne les photos, pas les vidéos", "die automatische Verbesserung gilt für Fotos, nicht für Videos", "la mejora automática es para fotos, no para vídeos", "a melhoria automática é para fotos, não para vídeos", "автоматичне покращення — для фото, не для відео", "автоматическое улучшение — для фото, а не для видео"],
    LocationInvalid => ["invalid location: latitude must be between -90 and 90, longitude between -180 and 180", "posizione non valida: la latitudine va da -90 a 90, la longitudine da -180 a 180", "lieu non valide : la latitude doit être comprise entre -90 et 90, la longitude entre -180 et 180", "ungültiger Ort: Breitengrad zwischen -90 und 90, Längengrad zwischen -180 und 180", "ubicación no válida: la latitud debe estar entre -90 y 90 y la longitud entre -180 y 180", "localização inválida: a latitude deve estar entre -90 e 90 e a longitude entre -180 e 180", "недійсне місце: широта має бути від -90 до 90, довгота від -180 до 180", "недопустимое место: широта должна быть от -90 до 90, долгота от -180 до 180"],
    GridIdOutOfRange => ["item id {id} is out of range", "id dell'elemento {id} fuori intervallo", "l’identifiant d’élément {id} est hors limites", "Objekt-ID {id} außerhalb des gültigen Bereichs", "el id del elemento {id} está fuera de rango", "o id do item {id} está fora do intervalo", "ідентифікатор об’єкта {id} поза діапазоном", "идентификатор объекта {id} вне диапазона"],
    AssetNotFound => ["item {id} doesn’t exist", "asset {id} inesistente", "l’élément {id} n’existe pas", "Objekt {id} existiert nicht", "el elemento {id} no existe", "o item {id} não existe", "об’єкт {id} не існує", "объект {id} не существует"],
    FaceNotFound => ["face {id} doesn’t exist", "volto {id} inesistente", "le visage {id} n’existe pas", "Gesicht {id} existiert nicht", "la cara {id} no existe", "o rosto {id} não existe", "обличчя {id} не існує", "лицо {id} не существует"],
    ThumbUnavailable => ["thumbnail not available", "miniatura non disponibile", "vignette non disponible", "Miniatur nicht verfügbar", "miniatura no disponible", "miniatura indisponível", "мініатюра недоступна", "миниатюра недоступна"],
    ExportMismatch => ["{name}: the exported content doesn’t match the original", "{name}: il contenuto esportato non corrisponde all'originale", "{name} : le contenu exporté ne correspond pas à l’original", "{name}: Der exportierte Inhalt stimmt nicht mit dem Original überein", "{name}: el contenido exportado no coincide con el original", "{name}: o conteúdo exportado não corresponde ao original", "{name}: експортований вміст не збігається з оригіналом", "{name}: экспортированное содержимое не совпадает с оригиналом"],
    FaceDetectionModel => ["face detection model", "modello rilevamento volti", "modèle de détection des visages", "Modell zur Gesichtsdetektion", "modelo de detección de caras", "modelo de detecção de rostos", "модель виявлення облич", "модель обнаружения лиц"],
    FaceRecognitionModel => ["face recognition model", "modello riconoscimento volti", "modèle de reconnaissance des visages", "Modell zur Gesichtserkennung", "modelo de reconocimiento de caras", "modelo de reconhecimento de rostos", "модель розпізнавання облич", "модель распознавания лиц"],

    // ---- Free space, unreadable folders, orphan recovery, verification
    // log, library lock, file names ----
    NotEnoughSpace => [
        "not enough free space on the library’s disk: the import needs about {needed}, but only {free} are free. Free up space or move the library to a larger disk.",
        "spazio libero insufficiente sul disco della libreria: l'import richiede circa {needed}, ma ne restano solo {free}. Libera spazio o sposta la libreria su un disco più grande.",
        "espace libre insuffisant sur le disque de la photothèque : l’importation nécessite environ {needed}, mais il ne reste que {free}. Libérez de l’espace ou déplacez la photothèque sur un disque plus grand.",
        "nicht genug freier Speicher auf dem Laufwerk der Mediathek: Der Import braucht etwa {needed}, frei sind nur {free}. Gib Speicher frei oder verschiebe die Mediathek auf ein größeres Laufwerk.",
        "no hay suficiente espacio libre en el disco de la fototeca: la importación necesita unos {needed}, pero solo quedan {free}. Libera espacio o mueve la fototeca a un disco más grande.",
        "espaço livre insuficiente no disco da fototeca: a importação precisa de cerca de {needed}, mas só restam {free}. Libere espaço ou mova a fototeca para um disco maior.",
        "недостатньо вільного місця на диску медіатеки: для імпорту потрібно близько {needed}, а вільно лише {free}. Звільніть місце або перемістіть медіатеку на більший диск.",
        "недостаточно свободного места на диске медиатеки: для импорта нужно около {needed}, а свободно только {free}. Освободите место или переместите медиатеку на диск побольше.",
    ],
    ScanUnreadable => [
        "{path}: can’t be read ({error})",
        "{path}: non leggibile ({error})",
        "{path} : illisible ({error})",
        "{path}: nicht lesbar ({error})",
        "{path}: no se puede leer ({error})",
        "{path}: não pode ser lido ({error})",
        "{path}: не вдається прочитати ({error})",
        "{path}: не удается прочитать ({error})",
    ],
    ScanNeedsFullDiskAccess => [
        "{path}: macOS denied access. Give PhotoApp Full Disk Access (System Settings → Privacy & Security → Full Disk Access), then import again.",
        "{path}: macOS ha negato l'accesso. Concedi a PhotoApp l'Accesso completo al disco (Impostazioni di Sistema → Privacy e sicurezza → Accesso completo al disco), poi ripeti l'import.",
        "{path} : macOS a refusé l’accès. Accordez à PhotoApp l’accès complet au disque (Réglages Système → Confidentialité et sécurité → Accès complet au disque), puis relancez l’importation.",
        "{path}: macOS hat den Zugriff verweigert. Erteile PhotoApp den Festplattenvollzugriff (Systemeinstellungen → Datenschutz & Sicherheit → Festplattenvollzugriff) und importiere erneut.",
        "{path}: macOS ha denegado el acceso. Da a PhotoApp acceso total al disco (Ajustes del Sistema → Privacidad y seguridad → Acceso total al disco) y vuelve a importar.",
        "{path}: o macOS negou o acesso. Conceda ao PhotoApp Acesso Total ao Disco (Ajustes do Sistema → Privacidade e Segurança → Acesso Total ao Disco) e importe novamente.",
        "{path}: macOS заборонила доступ. Надайте PhotoApp повний доступ до диска (Системні параметри → Приватність і безпека → Повний доступ до диска) і повторіть імпорт.",
        "{path}: macOS запретила доступ. Предоставьте PhotoApp полный доступ к диску (Системные настройки → Конфиденциальность и безопасность → Полный доступ к диску) и повторите импорт.",
    ],
    // On-disk name of a recovered file: "<prefix>-<hash>.<ext>".
    RecoveredPrefix => ["recovered", "recuperato", "récupéré", "wiederhergestellt", "recuperado", "recuperado", "відновлено", "восстановлено"],
    VerifyLogHeader => [
        "PhotoApp {version} — library verification of {date}\nOriginals checked: {checked}  Damaged: {corrupt}  Unreadable: {unreadable}\n",
        "PhotoApp {version} — verifica della libreria del {date}\nOriginali controllati: {checked}  Rovinati: {corrupt}  Illeggibili: {unreadable}\n",
        "PhotoApp {version} — vérification de la photothèque du {date}\nOriginaux contrôlés : {checked}  Endommagés : {corrupt}  Illisibles : {unreadable}\n",
        "PhotoApp {version} — Prüfung der Mediathek vom {date}\nGeprüfte Originale: {checked}  Beschädigt: {corrupt}  Nicht lesbar: {unreadable}\n",
        "PhotoApp {version} — verificación de la fototeca del {date}\nOriginales comprobados: {checked}  Dañados: {corrupt}  Ilegibles: {unreadable}\n",
        "PhotoApp {version} — verificação da fototeca de {date}\nOriginais verificados: {checked}  Danificados: {corrupt}  Ilegíveis: {unreadable}\n",
        "PhotoApp {version} — перевірка медіатеки від {date}\nПеревірено оригіналів: {checked}  Пошкоджені: {corrupt}  Нечитабельні: {unreadable}\n",
        "PhotoApp {version} — проверка медиатеки от {date}\nПроверено оригиналов: {checked}  Повреждены: {corrupt}  Нечитаемые: {unreadable}\n",
    ],
    VerifyLogStopped => ["Verification stopped before the end.", "Verifica interrotta prima della fine.", "Vérification interrompue avant la fin.", "Prüfung vor dem Ende abgebrochen.", "Verificación detenida antes del final.", "Verificação interrompida antes do fim.", "Перевірку зупинено до завершення.", "Проверка остановлена до завершения."],
    VerifyLogCorrupt => [
        "Damaged originals (the content no longer matches what was imported; import the source again to repair them):",
        "Originali rovinati (il contenuto non corrisponde più a quello importato; reimporta la sorgente per ripararli):",
        "Originaux endommagés (le contenu ne correspond plus à ce qui a été importé ; réimportez la source pour les réparer) :",
        "Beschädigte Originale (der Inhalt stimmt nicht mehr mit dem Import überein; importiere die Quelle erneut, um sie zu reparieren):",
        "Originales dañados (el contenido ya no coincide con lo importado; vuelve a importar la fuente para repararlos):",
        "Originais danificados (o conteúdo já não corresponde ao importado; importe a origem novamente para repará-los):",
        "Пошкоджені оригінали (вміст більше не збігається з імпортованим; імпортуйте джерело ще раз, щоб відновити їх):",
        "Поврежденные оригиналы (содержимое больше не совпадает с импортированным; импортируйте источник снова, чтобы восстановить их):",
    ],
    VerifyLogUnreadable => [
        "Unreadable originals (disk error, missing file or disconnected disk: not necessarily damaged):",
        "Originali illeggibili (errore del disco, file mancante o disco scollegato: non per forza rovinati):",
        "Originaux illisibles (erreur de disque, fichier manquant ou disque déconnecté : pas forcément endommagés) :",
        "Nicht lesbare Originale (Laufwerksfehler, fehlende Datei oder getrenntes Laufwerk: nicht unbedingt beschädigt):",
        "Originales ilegibles (error de disco, archivo ausente o disco desconectado: no necesariamente dañados):",
        "Originais ilegíveis (erro de disco, arquivo ausente ou disco desconectado: não necessariamente danificados):",
        "Нечитабельні оригінали (помилка диска, відсутній файл або відключений диск: не обов’язково пошкоджені):",
        "Нечитаемые оригиналы (ошибка диска, отсутствующий файл или отключенный диск: не обязательно повреждены):",
    ],
    LockOwnerUnknown => ["another computer or app", "un altro computer o un'altra app", "un autre ordinateur ou une autre app", "einem anderen Computer oder einer anderen App", "otro ordenador u otra app", "outro computador ou outro app", "іншому комп’ютері чи програмі", "другом компьютере или приложении"],
    LibraryLocked => [
        "this library is already open in PhotoApp on {who}. Close it there, then try again.",
        "questa libreria è già aperta in PhotoApp su {who}. Chiudila lì, poi riprova.",
        "cette photothèque est déjà ouverte dans PhotoApp sur {who}. Fermez-la là-bas, puis réessayez.",
        "diese Mediathek ist bereits in PhotoApp auf {who} geöffnet. Schließe sie dort und versuche es erneut.",
        "esta fototeca ya está abierta en PhotoApp en {who}. Ciérrala allí y vuelve a intentarlo.",
        "esta fototeca já está aberta no PhotoApp em {who}. Feche-a lá e tente novamente.",
        "цю медіатеку вже відкрито в PhotoApp на {who}. Закрийте її там і спробуйте ще раз.",
        "эта медиатека уже открыта в PhotoApp на {who}. Закройте ее там и повторите попытку.",
    ],
    UnitMB => ["MB", "MB", "Mo", "MB", "MB", "MB", "МБ", "МБ"],
    UnitGB => ["GB", "GB", "Go", "GB", "GB", "GB", "ГБ", "ГБ"],
    // Exported edited version: "<name> (edited).jpg".
    EditedSuffix => ["edited", "modificata", "modifiée", "bearbeitet", "editada", "editada", "змінено", "изменено"],
    // Name of an exported file whose name is empty or invalid.
    PhotoFallbackName => ["photo", "foto", "photo", "Foto", "foto", "foto", "фото", "фото"],
    AppleUnmatched => [
        "{path}: not imported — this file in the Photos library doesn’t belong to any photo or video",
        "{path}: non importato — questo file della libreria di Foto non appartiene a nessuna foto o video",
        "{path} : non importé — ce fichier de la photothèque Photos n’appartient à aucune photo ni vidéo",
        "{path}: nicht importiert — diese Datei der Fotos-Mediathek gehört zu keinem Foto oder Video",
        "{path}: no importado — este archivo de la fototeca de Fotos no pertenece a ninguna foto o vídeo",
        "{path}: não importado — este arquivo da fototeca do Fotos não pertence a nenhuma foto ou vídeo",
        "{path}: не імпортовано — цей файл медіатеки «Фото» не належить жодному фото чи відео",
        "{path}: не импортирован — этот файл медиатеки «Фото» не относится ни к одному фото или видео",
    ],
    // ---- Web addresses, end-of-import check, catalog backup, disks
    // without locking, updates ----
    AddressNotAllowed => ["only web addresses (http or https) can be opened", "si possono aprire solo indirizzi web (http o https)", "seules les adresses web (http ou https) peuvent être ouvertes", "nur Webadressen (http oder https) können geöffnet werden", "solo se pueden abrir direcciones web (http o https)", "só é possível abrir endereços web (http ou https)", "можна відкривати лише вебадреси (http або https)", "можно открывать только веб-адреса (http или https)"],
    ImportVerifyFailedNoBackup => [
        "{name}: the copy in the library doesn’t match the imported file (no catalog backup was made before this small import; the recent automatic backup is still available)",
        "{name}: la copia nella libreria non corrisponde al file importato (prima di questo import piccolo non è stato fatto un backup del catalogo; resta disponibile il backup automatico recente)",
        "{name} : la copie dans la photothèque ne correspond pas au fichier importé (aucune sauvegarde du catalogue n’a été faite avant cette petite importation ; la sauvegarde automatique récente reste disponible)",
        "{name}: Die Kopie in der Mediathek stimmt nicht mit der importierten Datei überein (vor diesem kleinen Import wurde kein Katalog-Backup erstellt; das aktuelle automatische Backup ist weiterhin vorhanden)",
        "{name}: la copia de la fototeca no coincide con el archivo importado (no se hizo copia de seguridad del catálogo antes de esta importación pequeña; sigue disponible la copia automática reciente)",
        "{name}: a cópia na fototeca não corresponde ao arquivo importado (não foi feito backup do catálogo antes desta importação pequena; o backup automático recente continua disponível)",
        "{name}: копія в медіатеці не збігається з імпортованим файлом (перед цим невеликим імпортом резервну копію каталогу не створювали; нещодавня автоматична копія доступна)",
        "{name}: копия в медиатеке не совпадает с импортированным файлом (перед этим небольшим импортом резервная копия каталога не создавалась; недавняя автоматическая копия доступна)",
    ],
    ImportVerifyUnreadable => [
        "{name}: the copy in the library could not be read back to check it (disk error or disconnected disk). It was kept: run “Verify library” when the disk is working again.",
        "{name}: la copia nella libreria non si è potuta rileggere per controllarla (errore del disco o disco scollegato). È stata tenuta: esegui “Verifica libreria” quando il disco funziona di nuovo.",
        "{name} : la copie dans la photothèque n’a pas pu être relue pour la contrôler (erreur de disque ou disque déconnecté). Elle a été conservée : lancez « Vérifier la photothèque » quand le disque fonctionne à nouveau.",
        "{name}: Die Kopie in der Mediathek konnte zur Prüfung nicht erneut gelesen werden (Laufwerksfehler oder getrenntes Laufwerk). Sie wurde behalten: Führe „Mediathek prüfen“ aus, wenn das Laufwerk wieder funktioniert.",
        "{name}: no se ha podido volver a leer la copia de la fototeca para comprobarla (error de disco o disco desconectado). Se ha conservado: ejecuta «Verificar fototeca» cuando el disco vuelva a funcionar.",
        "{name}: não foi possível reler a cópia na fototeca para verificá-la (erro de disco ou disco desconectado). Ela foi mantida: execute “Verificar fototeca” quando o disco voltar a funcionar.",
        "{name}: копію в медіатеці не вдалося перечитати для перевірки (помилка диска або диск відключено). Її збережено: запустіть «Перевірити медіатеку», коли диск знову працюватиме.",
        "{name}: копию в медиатеке не удалось перечитать для проверки (ошибка диска или диск отключен). Она сохранена: запустите «Проверить медиатеку», когда диск снова заработает.",
    ],
    CatalogNotDurable => [
        "the catalog could not be fully written to disk at the end of the import ({error}). The imported items are there, but a power cut now could lose the latest changes: don’t disconnect the disk and check the library.",
        "alla fine dell'import il catalogo non si è potuto scrivere del tutto sul disco ({error}). Gli elementi importati ci sono, ma un'interruzione di corrente adesso potrebbe far perdere le ultime modifiche: non scollegare il disco e controlla la libreria.",
        "le catalogue n’a pas pu être entièrement écrit sur le disque à la fin de l’importation ({error}). Les éléments importés sont là, mais une coupure de courant maintenant pourrait faire perdre les dernières modifications : ne déconnectez pas le disque et vérifiez la photothèque.",
        "der Katalog konnte am Ende des Imports nicht vollständig auf das Laufwerk geschrieben werden ({error}). Die importierten Objekte sind vorhanden, aber ein Stromausfall jetzt könnte die letzten Änderungen kosten: Trenne das Laufwerk nicht und prüfe die Mediathek.",
        "al final de la importación no se ha podido escribir el catálogo por completo en el disco ({error}). Los elementos importados están, pero un corte de luz ahora podría hacer perder los últimos cambios: no desconectes el disco y comprueba la fototeca.",
        "no fim da importação não foi possível gravar o catálogo por completo no disco ({error}). Os itens importados estão lá, mas uma queda de energia agora pode fazer perder as últimas alterações: não desconecte o disco e verifique a fototeca.",
        "наприкінці імпорту каталог не вдалося повністю записати на диск ({error}). Імпортовані елементи є, але вимкнення живлення зараз може призвести до втрати останніх змін: не відключайте диск і перевірте медіатеку.",
        "в конце импорта каталог не удалось полностью записать на диск ({error}). Импортированные объекты есть, но отключение питания сейчас может привести к потере последних изменений: не отключайте диск и проверьте медиатеку.",
    ],
    BackupNoSpace => [
        "not enough free space for a catalog backup: about {needed} are needed, but only {free} are free",
        "spazio libero insufficiente per un backup del catalogo: servono circa {needed}, ma ne restano solo {free}",
        "espace libre insuffisant pour une sauvegarde du catalogue : il faut environ {needed}, mais il ne reste que {free}",
        "nicht genug freier Speicher für ein Katalog-Backup: etwa {needed} werden benötigt, frei sind nur {free}",
        "no hay suficiente espacio libre para una copia de seguridad del catálogo: se necesitan unos {needed}, pero solo quedan {free}",
        "espaço livre insuficiente para um backup do catálogo: são necessários cerca de {needed}, mas só restam {free}",
        "недостатньо вільного місця для резервної копії каталогу: потрібно близько {needed}, а вільно лише {free}",
        "недостаточно свободного места для резервной копии каталога: нужно около {needed}, а свободно только {free}",
    ],
    MigrationNoSpace => [
        "This library must be updated to work with this version of the app, and a copy of its catalog is made first. There isn’t enough free space for it: about {needed} are needed, but only {free} are free. Free up some space on the library’s disk and open it again. Nothing has been changed.",
        "Questa libreria va aggiornata per funzionare con questa versione dell'app, e prima si fa una copia del suo catalogo. Non c'è abbastanza spazio libero: servono circa {needed}, ma ne restano solo {free}. Libera un po' di spazio sul disco della libreria e aprila di nuovo. Non è stato cambiato nulla.",
        "Cette photothèque doit être mise à jour pour fonctionner avec cette version de l’app, et une copie de son catalogue est faite d’abord. L’espace libre est insuffisant : il faut environ {needed}, mais il ne reste que {free}. Libérez de l’espace sur le disque de la photothèque et ouvrez-la à nouveau. Rien n’a été modifié.",
        "Diese Mediathek muss für diese Version der App aktualisiert werden, und vorher wird eine Kopie ihres Katalogs angelegt. Dafür ist nicht genug Speicher frei: etwa {needed} werden benötigt, frei sind nur {free}. Gib auf dem Laufwerk der Mediathek etwas Speicher frei und öffne sie erneut. Es wurde nichts verändert.",
        "Esta fototeca debe actualizarse para funcionar con esta versión de la app, y antes se hace una copia de su catálogo. No hay suficiente espacio libre: se necesitan unos {needed}, pero solo quedan {free}. Libera algo de espacio en el disco de la fototeca y ábrela de nuevo. No se ha cambiado nada.",
        "Esta fototeca precisa ser atualizada para funcionar com esta versão do app, e antes é feita uma cópia do seu catálogo. Não há espaço livre suficiente: são necessários cerca de {needed}, mas só restam {free}. Libere algum espaço no disco da fototeca e abra-a novamente. Nada foi alterado.",
        "Цю медіатеку потрібно оновити для роботи з цією версією застосунку, а перед цим створюється копія її каталогу. Для цього недостатньо вільного місця: потрібно близько {needed}, а вільно лише {free}. Звільніть трохи місця на диску медіатеки й відкрийте її знову. Нічого не змінено.",
        "Эту медиатеку нужно обновить для работы с этой версией приложения, а перед этим создаётся копия её каталога. Для этого недостаточно свободного места: нужно около {needed}, а свободно только {free}. Освободите немного места на диске медиатеки и откройте её снова. Ничего не изменено.",
    ],
    AutoBackupFailing => [
        "Automatic catalog backups have been failing ({count} times in a row) and there has been no successful one for more than 3 days. Last error: {error}",
        "I backup automatici del catalogo non riescono ({count} volte di fila) e non ce n'è uno riuscito da più di 3 giorni. Ultimo errore: {error}",
        "Les sauvegardes automatiques du catalogue échouent ({count} fois de suite) et aucune n’a réussi depuis plus de 3 jours. Dernière erreur : {error}",
        "Die automatischen Katalog-Backups schlagen fehl ({count}-mal in Folge) und seit mehr als 3 Tagen ist keines gelungen. Letzter Fehler: {error}",
        "Las copias de seguridad automáticas del catálogo están fallando ({count} veces seguidas) y no hay ninguna correcta desde hace más de 3 días. Último error: {error}",
        "Os backups automáticos do catálogo estão falhando ({count} vezes seguidas) e não há nenhum bem-sucedido há mais de 3 dias. Último erro: {error}",
        "Автоматичні резервні копії каталогу не вдаються ({count} разів поспіль), і вдалої немає вже понад 3 дні. Остання помилка: {error}",
        "Автоматические резервные копии каталога не удаются ({count} раз подряд), и удачной нет уже больше 3 дней. Последняя ошибка: {error}",
    ],
    LockUnsupported => [
        "The disk of this library doesn’t support file locking (some network drives): PhotoApp can’t stop another computer from opening it at the same time. Open it from one computer at a time.",
        "Il disco di questa libreria non supporta il blocco dei file (alcuni dischi di rete): PhotoApp non può impedire che un altro computer la apra contemporaneamente. Aprila da un computer alla volta.",
        "Le disque de cette photothèque ne prend pas en charge le verrouillage des fichiers (certains disques réseau) : PhotoApp ne peut pas empêcher un autre ordinateur de l’ouvrir en même temps. Ouvrez-la depuis un seul ordinateur à la fois.",
        "Das Laufwerk dieser Mediathek unterstützt keine Dateisperren (manche Netzlaufwerke): PhotoApp kann nicht verhindern, dass ein anderer Computer sie gleichzeitig öffnet. Öffne sie immer nur auf einem Computer.",
        "El disco de esta fototeca no admite el bloqueo de archivos (algunas unidades de red): PhotoApp no puede impedir que otro ordenador la abra a la vez. Ábrela desde un solo ordenador cada vez.",
        "O disco desta fototeca não suporta o bloqueio de arquivos (alguns discos de rede): o PhotoApp não pode impedir que outro computador a abra ao mesmo tempo. Abra-a em um computador de cada vez.",
        "Диск цієї медіатеки не підтримує блокування файлів (деякі мережеві диски): PhotoApp не може завадити іншому комп’ютеру відкрити її одночасно. Відкривайте її лише на одному комп’ютері.",
        "Диск этой медиатеки не поддерживает блокировку файлов (некоторые сетевые диски): PhotoApp не может помешать другому компьютеру открыть ее одновременно. Открывайте ее только на одном компьютере.",
    ],
    LockUnsupportedOther => [
        "The disk of this library doesn’t support file locking (some network drives), and it was last opened by PhotoApp on {who}. If it is still open there, close it before making changes here.",
        "Il disco di questa libreria non supporta il blocco dei file (alcuni dischi di rete) e l'ultima ad aprirla è stata PhotoApp su {who}. Se è ancora aperta lì, chiudila prima di fare modifiche qui.",
        "Le disque de cette photothèque ne prend pas en charge le verrouillage des fichiers (certains disques réseau) et elle a été ouverte en dernier par PhotoApp sur {who}. Si elle y est encore ouverte, fermez-la avant de faire des modifications ici.",
        "Das Laufwerk dieser Mediathek unterstützt keine Dateisperren (manche Netzlaufwerke), und zuletzt wurde sie von PhotoApp auf {who} geöffnet. Wenn sie dort noch geöffnet ist, schließe sie, bevor du hier etwas änderst.",
        "El disco de esta fototeca no admite el bloqueo de archivos (algunas unidades de red) y la última en abrirla fue PhotoApp en {who}. Si sigue abierta allí, ciérrala antes de hacer cambios aquí.",
        "O disco desta fototeca não suporta o bloqueio de arquivos (alguns discos de rede) e ela foi aberta por último pelo PhotoApp em {who}. Se ainda estiver aberta lá, feche-a antes de fazer alterações aqui.",
        "Диск цієї медіатеки не підтримує блокування файлів (деякі мережеві диски), а востаннє її відкривав PhotoApp на {who}. Якщо вона там ще відкрита, закрийте її, перш ніж щось змінювати тут.",
        "Диск этой медиатеки не поддерживает блокировку файлов (некоторые сетевые диски), а последним ее открывал PhotoApp на {who}. Если она там еще открыта, закройте ее, прежде чем что-то менять здесь.",
    ],
    PhasePreparing => ["Preparing", "Preparazione", "Préparation", "Vorbereitung", "Preparando", "Preparando", "Підготовка", "Подготовка"],
    UpdateChanged => [
        "A newer update ({version}) is now available. Check for updates again",
        "Ora è disponibile un aggiornamento più recente ({version}). Controlla di nuovo gli aggiornamenti",
        "Une mise à jour plus récente ({version}) est maintenant disponible. Recherchez à nouveau les mises à jour",
        "Inzwischen ist ein neueres Update ({version}) verfügbar. Suche erneut nach Updates",
        "Ahora hay una actualización más reciente ({version}). Vuelve a buscar actualizaciones",
        "Agora há uma atualização mais recente ({version}). Verifique as atualizações novamente",
        "Тепер доступне новіше оновлення ({version}). Перевірте оновлення ще раз",
        "Теперь доступно более новое обновление ({version}). Проверьте обновления еще раз",
    ],
    UpdateBusy => [
        "wait for the import, export or verification in progress to finish before updating",
        "aspetta che finisca l'import, l'export o la verifica in corso prima di aggiornare",
        "attendez la fin de l’importation, de l’exportation ou de la vérification en cours avant de mettre à jour",
        "warte, bis der laufende Import, Export oder die Prüfung beendet ist, bevor du aktualisierst",
        "espera a que termine la importación, exportación o verificación en curso antes de actualizar",
        "aguarde o fim da importação, exportação ou verificação em andamento antes de atualizar",
        "дочекайтеся завершення імпорту, експорту чи перевірки перед оновленням",
        "дождитесь завершения импорта, экспорта или проверки перед обновлением",
    ],
    // ---- Backup before import, result of the final check, damaged
    // catalog ----
    PhaseBackup => ["Backing up the catalog", "Backup del catalogo", "Sauvegarde du catalogue", "Katalog wird gesichert", "Copia de seguridad del catálogo", "Backup do catálogo", "Резервне копіювання каталогу", "Резервное копирование каталога"],
    ImportWithoutBackup => [
        "No catalog backup was made before this import: {error}. The import went ahead because you chose “Import anyway”.",
        "Prima di questo import non è stato fatto un backup del catalogo: {error}. L'import è andato avanti perché hai scelto “Importa comunque”.",
        "Aucune sauvegarde du catalogue n’a été faite avant cette importation : {error}. L’importation a continué car vous avez choisi « Importer quand même ».",
        "Vor diesem Import wurde kein Katalog-Backup erstellt: {error}. Der Import wurde fortgesetzt, weil du „Trotzdem importieren“ gewählt hast.",
        "No se hizo copia de seguridad del catálogo antes de esta importación: {error}. La importación continuó porque elegiste «Importar de todos modos».",
        "Não foi feito backup do catálogo antes desta importação: {error}. A importação continuou porque você escolheu “Importar mesmo assim”.",
        "Перед цим імпортом резервну копію каталогу не створено: {error}. Імпорт продовжено, бо ви вибрали «Імпортувати попри це».",
        "Перед этим импортом резервная копия каталога не создана: {error}. Импорт продолжен, потому что вы выбрали «Импортировать все равно».",
    ],
    ImportVerifyFailedEmptyCatalog => [
        "{name}: the copy in the library doesn’t match the imported file (the library was empty before this import, so there was no catalog to back up)",
        "{name}: la copia nella libreria non corrisponde al file importato (prima di questo import la libreria era vuota, quindi non c'era un catalogo di cui fare il backup)",
        "{name} : la copie dans la photothèque ne correspond pas au fichier importé (la photothèque était vide avant cette importation, il n’y avait donc pas de catalogue à sauvegarder)",
        "{name}: Die Kopie in der Mediathek stimmt nicht mit der importierten Datei überein (die Mediathek war vor diesem Import leer, es gab also keinen Katalog zu sichern)",
        "{name}: la copia de la fototeca no coincide con el archivo importado (la fototeca estaba vacía antes de esta importación, así que no había catálogo que copiar)",
        "{name}: a cópia na fototeca não corresponde ao arquivo importado (a fototeca estava vazia antes desta importação, então não havia catálogo para fazer backup)",
        "{name}: копія в медіатеці не збігається з імпортованим файлом (перед цим імпортом медіатека була порожня, тож резервувати каталог не було потреби)",
        "{name}: копия в медиатеке не совпадает с импортированным файлом (перед этим импортом медиатека была пуста, поэтому резервировать каталог не требовалось)",
    ],
    ImportVerifyFailedNoSpace => [
        "{name}: the copy in the library doesn’t match the imported file (no catalog backup could be made before this import for lack of space)",
        "{name}: la copia nella libreria non corrisponde al file importato (prima di questo import non si è potuto fare un backup del catalogo per mancanza di spazio)",
        "{name} : la copie dans la photothèque ne correspond pas au fichier importé (aucune sauvegarde du catalogue n’a pu être faite avant cette importation, faute d’espace)",
        "{name}: Die Kopie in der Mediathek stimmt nicht mit der importierten Datei überein (vor diesem Import konnte mangels Speicherplatz kein Katalog-Backup erstellt werden)",
        "{name}: la copia de la fototeca no coincide con el archivo importado (no se pudo hacer copia de seguridad del catálogo antes de esta importación por falta de espacio)",
        "{name}: a cópia na fototeca não corresponde ao arquivo importado (não foi possível fazer backup do catálogo antes desta importação por falta de espaço)",
        "{name}: копія в медіатеці не збігається з імпортованим файлом (перед цим імпортом не вдалося створити резервну копію каталогу через брак місця)",
        "{name}: копия в медиатеке не совпадает с импортированным файлом (перед этим импортом не удалось создать резервную копию каталога из-за нехватки места)",
    ],
    ImportMarkFailed => [
        "{name}: the result of the check could not be saved in the catalog ({error}). Run “Verify library” to record it.",
        "{name}: l'esito del controllo non si è potuto salvare nel catalogo ({error}). Esegui “Verifica libreria” per registrarlo.",
        "{name} : le résultat du contrôle n’a pas pu être enregistré dans le catalogue ({error}). Lancez « Vérifier la photothèque » pour l’enregistrer.",
        "{name}: Das Ergebnis der Prüfung konnte nicht im Katalog gespeichert werden ({error}). Führe „Mediathek prüfen“ aus, um es zu erfassen.",
        "{name}: no se ha podido guardar el resultado de la comprobación en el catálogo ({error}). Ejecuta «Verificar fototeca» para registrarlo.",
        "{name}: não foi possível salvar o resultado da verificação no catálogo ({error}). Execute “Verificar fototeca” para registrá-lo.",
        "{name}: результат перевірки не вдалося зберегти в каталозі ({error}). Запустіть «Перевірити медіатеку», щоб його записати.",
        "{name}: результат проверки не удалось сохранить в каталоге ({error}). Запустите «Проверить медиатеку», чтобы его записать.",
    ],
    ImportLogNotWritten => [
        "The import log could not be written to the library’s “logs” folder ({error}).",
        "Il registro dell'import non si è potuto scrivere nella cartella “logs” della libreria ({error}).",
        "Le journal de l’importation n’a pas pu être écrit dans le dossier « logs » de la photothèque ({error}).",
        "Das Importprotokoll konnte nicht in den Ordner „logs“ der Mediathek geschrieben werden ({error}).",
        "No se ha podido escribir el registro de la importación en la carpeta «logs» de la fototeca ({error}).",
        "Não foi possível gravar o registro da importação na pasta “logs” da fototeca ({error}).",
        "Журнал імпорту не вдалося записати в папку «logs» медіатеки ({error}).",
        "Журнал импорта не удалось записать в папку «logs» медиатеки ({error}).",
    ],
    SourceChanged => ["the original file has changed or is gone", "il file di origine è cambiato o non c'è più", "le fichier d’origine a changé ou a disparu", "die Originaldatei wurde geändert oder ist nicht mehr da", "el archivo de origen ha cambiado o ya no está", "o arquivo de origem mudou ou não existe mais", "вихідний файл змінився або зник", "исходный файл изменился или исчез"],
    RewriteStillDamaged => ["the copy written again was damaged too", "anche la copia riscritta era danneggiata", "la copie réécrite était aussi endommagée", "auch die neu geschriebene Kopie war beschädigt", "la copia reescrita también estaba dañada", "a cópia regravada também estava danificada", "повторно записана копія теж пошкоджена", "повторно записанная копия тоже повреждена"],
    ConcurrentCopyDamaged => ["the copy of the same content saved in the meantime is damaged", "la copia dello stesso contenuto salvata nel frattempo è danneggiata", "la copie du même contenu enregistrée entre-temps est endommagée", "die in der Zwischenzeit gespeicherte Kopie desselben Inhalts ist beschädigt", "la copia del mismo contenido guardada mientras tanto está dañada", "a cópia do mesmo conteúdo guardada entretanto está danificada", "копія того самого вмісту, збережена тим часом, пошкоджена", "копия того же содержимого, сохранённая тем временем, повреждена"],
    CatalogDamaged => [
        "the library catalog is damaged (its format version is not valid). Restore a catalog backup.",
        "il catalogo della libreria è danneggiato (la versione del formato non è valida). Ripristina un backup del catalogo.",
        "le catalogue de la photothèque est endommagé (sa version de format n’est pas valide). Restaurez une sauvegarde du catalogue.",
        "der Katalog der Mediathek ist beschädigt (seine Formatversion ist ungültig). Stelle ein Katalog-Backup wieder her.",
        "el catálogo de la fototeca está dañado (su versión de formato no es válida). Restaura una copia de seguridad del catálogo.",
        "o catálogo da fototeca está danificado (a versão do formato não é válida). Restaure um backup do catálogo.",
        "каталог медіатеки пошкоджено (версія формату недійсна). Відновіть резервну копію каталогу.",
        "каталог медиатеки поврежден (версия формата недействительна). Восстановите резервную копию каталога.",
    ],
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `{name}` placeholders of a text, in order.
    fn placeholders(t: &str) -> Vec<&str> {
        let mut v: Vec<&str> = t
            .split('{')
            .skip(1)
            .filter_map(|s| s.split_once('}').map(|(n, _)| n))
            .collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn every_language_has_every_key() {
        // As many rows as keys (the compiler checks the columns).
        assert_eq!(TABLE.len(), Key::ALL.len());
        for &key in Key::ALL {
            let reference = placeholders(tr_in(key, Lang::En));
            for lang in Lang::ALL {
                let t = tr_in(key, lang);
                assert!(!t.trim().is_empty(), "{key:?} is empty in {}", lang.code());
                assert_eq!(
                    placeholders(t),
                    reference,
                    "{key:?}: placeholders differ in {}",
                    lang.code()
                );
            }
        }
    }

    #[test]
    fn tags_map_to_languages() {
        assert_eq!(Lang::from_tag("it-IT"), Some(Lang::It));
        assert_eq!(Lang::from_tag("pt_BR.UTF-8"), Some(Lang::Pt));
        assert_eq!(Lang::from_tag("UK"), Some(Lang::Uk));
        assert_eq!(Lang::from_tag("de@euro"), Some(Lang::De));
        assert_eq!(Lang::from_tag("ja-JP"), None);
        assert_eq!(Lang::from_tag("C"), None);
        assert_eq!(Lang::pick(["ja-JP", "fr-CA", "it"]), Lang::Fr);
        assert_eq!(Lang::pick(["zh-Hans"]), Lang::En);
        assert_eq!(Lang::pick(Vec::<String>::new()), Lang::En);
        for l in Lang::ALL {
            assert_eq!(Lang::from_tag(l.code()), Some(l));
        }
    }

    #[test]
    fn placeholders_are_filled() {
        let s = fill_template("{a} and {b} {c} {", &[("a", &1), ("b", &"two")]);
        assert_eq!(s, "1 and two {c} {");
        assert_eq!(
            tr_in(Key::NoLibraryOpen, Lang::It),
            "Nessuna libreria aperta"
        );
        assert_eq!(
            fill_template(
                tr_in(Key::EditorNotInstalled, Lang::En),
                &[("editor", &"darktable")]
            ),
            "darktable is not installed"
        );
    }
}
