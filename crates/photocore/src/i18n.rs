//! Localization of the user-facing texts produced in Rust (errors shown in
//! the interface, import phases, import log, native macOS menu).
//!
//! The language is chosen once at startup from the OS preferences (see
//! `set_lang`); until then, and outside the app (CLI, tests), it is English.
//! Every key has a text for every language: the table rows are fixed-size
//! arrays, so a missing translation does not compile.
//!
//! ```ignore
//! tr!(NoLibraryOpen)                    // -> &'static str
//! tr!(EditorNotInstalled, editor = id)  // -> String, fills "{editor}"
//! ```

use std::fmt::{Display, Write as _};
use std::sync::atomic::{AtomicU8, Ordering};

/// Supported languages, in the order of the columns of the table.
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
    pub const ALL: [Lang; LANGS] = [Lang::En, Lang::It, Lang::Fr, Lang::De, Lang::Es, Lang::Pt, Lang::Uk, Lang::Ru];

    /// ISO 639-1 code ("en", "it", …).
    pub fn code(self) -> &'static str {
        ["en", "it", "fr", "de", "es", "pt", "uk", "ru"][self as usize]
    }

    /// Language of a locale tag such as "it-IT", "pt_BR.UTF-8" or "uk":
    /// only the primary subtag counts. `None` if not supported.
    pub fn from_tag(tag: &str) -> Option<Lang> {
        let primary = tag.split(['-', '_', '.', '@']).next()?.trim();
        Lang::ALL.into_iter().find(|l| primary.eq_ignore_ascii_case(l.code()))
    }

    /// First supported language in a preference list (most preferred
    /// first), as macOS itself does to pick the app's localization;
    /// English if none is supported.
    pub fn pick<S: AsRef<str>>(tags: impl IntoIterator<Item = S>) -> Lang {
        tags.into_iter().find_map(|t| Lang::from_tag(t.as_ref())).unwrap_or(Lang::En)
    }
}

static LANG: AtomicU8 = AtomicU8::new(Lang::En as u8);

/// Sets the language of the texts (once, at startup).
pub fn set_lang(lang: Lang) {
    LANG.store(lang as u8, Ordering::Relaxed);
}

/// Current language.
pub fn lang() -> Lang {
    Lang::ALL.get(LANG.load(Ordering::Relaxed) as usize).copied().unwrap_or(Lang::En)
}

/// Text of a key in the current language.
pub fn tr(key: Key) -> &'static str {
    tr_in(key, lang())
}

/// Text of a key in a given language.
pub fn tr_in(key: Key, lang: Lang) -> &'static str {
    TABLE[key as usize][lang as usize]
}

/// Text of a key with its `{name}` placeholders filled in.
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
    // ---- macOS menu bar (AppKit's own wording in each language) ----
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
    ExportRunning => ["An export is already in progress", "Un export è già in corso", "Une exportation est déjà en cours", "Es läuft bereits ein Export", "Ya hay una exportación en curso", "Já há uma exportação em andamento", "Експорт уже триває", "Экспорт уже выполняется"],
    ModelTooLarge => ["{name}: the downloaded file is too large", "{name}: il file scaricato è troppo grande", "{name} : le fichier téléchargé est trop volumineux", "{name}: Die geladene Datei ist zu groß", "{name}: el archivo descargado es demasiado grande", "{name}: o arquivo baixado é grande demais", "{name}: завантажений файл завеликий", "{name}: загруженный файл слишком большой"],
    FaceModelsMissing => ["face models are missing", "modelli dei volti mancanti", "modèles de visages manquants", "Gesichtsmodelle fehlen", "faltan los modelos de caras", "modelos de rostos ausentes", "відсутні моделі облич", "отсутствуют модели лиц"],

    // ---- Engine (photocore) ----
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
        "{name}: the copy written to the library was damaged and the original file could no longer be read, so it was not imported. Import it again.",
        "{name}: la copia scritta nella libreria era danneggiata e il file di origine non era più leggibile, quindi non è stato importato. Importalo di nuovo.",
        "{name} : la copie écrite dans la photothèque était endommagée et le fichier d’origine n’était plus lisible ; il n’a donc pas été importé. Importez-le à nouveau.",
        "{name}: Die in die Mediathek geschriebene Kopie war beschädigt und die Originaldatei war nicht mehr lesbar, daher wurde sie nicht importiert. Importiere sie erneut.",
        "{name}: la copia escrita en la fototeca estaba dañada y el archivo de origen ya no se podía leer, por lo que no se ha importado. Vuelve a importarlo.",
        "{name}: a cópia gravada na fototeca estava danificada e o arquivo de origem não pôde mais ser lido, por isso não foi importado. Importe-o novamente.",
        "{name}: копія, записана в медіатеку, була пошкоджена, а вихідний файл уже не читався, тому його не імпортовано. Імпортуйте його ще раз.",
        "{name}: копия, записанная в медиатеку, была повреждена, а исходный файл больше не читался, поэтому он не импортирован. Импортируйте его снова.",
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
        "PhotoApp {version} — import of {date}\nSource: {source}\nNew: {imported}  Already in library: {duplicates}  Restored from the trash: {restored}  Previously deleted: {skipped}  Errors: {failed}\n\n",
        "PhotoApp {version} — import del {date}\nSorgente: {source}\nNuovi: {imported}  Già presenti: {duplicates}  Ripristinati dal cestino: {restored}  Eliminati in passato: {skipped}  Errori: {failed}\n\n",
        "PhotoApp {version} — importation du {date}\nSource : {source}\nNouveaux : {imported}  Déjà présents : {duplicates}  Récupérés de la corbeille : {restored}  Supprimés auparavant : {skipped}  Erreurs : {failed}\n\n",
        "PhotoApp {version} — Import vom {date}\nQuelle: {source}\nNeu: {imported}  Bereits vorhanden: {duplicates}  Aus dem Papierkorb wiederhergestellt: {restored}  Früher gelöscht: {skipped}  Fehler: {failed}\n\n",
        "PhotoApp {version} — importación del {date}\nOrigen: {source}\nNuevos: {imported}  Ya presentes: {duplicates}  Recuperados de la papelera: {restored}  Eliminados anteriormente: {skipped}  Errores: {failed}\n\n",
        "PhotoApp {version} — importação de {date}\nOrigem: {source}\nNovos: {imported}  Já presentes: {duplicates}  Recuperados do lixo: {restored}  Apagados anteriormente: {skipped}  Erros: {failed}\n\n",
        "PhotoApp {version} — імпорт від {date}\nДжерело: {source}\nНові: {imported}  Уже є: {duplicates}  Відновлені з кошика: {restored}  Видалені раніше: {skipped}  Помилки: {failed}\n\n",
        "PhotoApp {version} — импорт от {date}\nИсточник: {source}\nНовые: {imported}  Уже есть: {duplicates}  Восстановлены из корзины: {restored}  Удалены ранее: {skipped}  Ошибки: {failed}\n\n",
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
    // Folder created by an export grouped by album, for items in no album.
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
    GridIdOutOfRange => ["item id {id} is out of range", "id dell'elemento {id} fuori intervallo", "l’identifiant d’élément {id} est hors limites", "Objekt-ID {id} außerhalb des gültigen Bereichs", "el id del elemento {id} está fuera de rango", "o id do item {id} está fora do intervalo", "ідентифікатор об’єкта {id} поза діапазоном", "идентификатор объекта {id} вне диапазона"],
    AssetNotFound => ["item {id} doesn’t exist", "asset {id} inesistente", "l’élément {id} n’existe pas", "Objekt {id} existiert nicht", "el elemento {id} no existe", "o item {id} não existe", "об’єкт {id} не існує", "объект {id} не существует"],
    FaceNotFound => ["face {id} doesn’t exist", "volto {id} inesistente", "le visage {id} n’existe pas", "Gesicht {id} existiert nicht", "la cara {id} no existe", "o rosto {id} não existe", "обличчя {id} не існує", "лицо {id} не существует"],
    ThumbUnavailable => ["thumbnail not available", "miniatura non disponibile", "vignette non disponible", "Miniatur nicht verfügbar", "miniatura no disponible", "miniatura indisponível", "мініатюра недоступна", "миниатюра недоступна"],
    ExportMismatch => ["{name}: the exported content doesn’t match the original", "{name}: il contenuto esportato non corrisponde all'originale", "{name} : le contenu exporté ne correspond pas à l’original", "{name}: Der exportierte Inhalt stimmt nicht mit dem Original überein", "{name}: el contenido exportado no coincide con el original", "{name}: o conteúdo exportado não corresponde ao original", "{name}: експортований вміст не збігається з оригіналом", "{name}: экспортированное содержимое не совпадает с оригиналом"],
    FaceDetectionModel => ["face detection model", "modello rilevamento volti", "modèle de détection des visages", "Modell zur Gesichtsdetektion", "modelo de detección de caras", "modelo de detecção de rostos", "модель виявлення облич", "модель обнаружения лиц"],
    FaceRecognitionModel => ["face recognition model", "modello riconoscimento volti", "modèle de reconnaissance des visages", "Modell zur Gesichtserkennung", "modelo de reconocimiento de caras", "modelo de reconhecimento de rostos", "модель розпізнавання облич", "модель распознавания лиц"],
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `{name}` placeholders of a text, sorted.
    fn placeholders(t: &str) -> Vec<&str> {
        let mut v: Vec<&str> = t.split('{').skip(1).filter_map(|s| s.split_once('}').map(|(n, _)| n)).collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn every_language_has_every_key() {
        // Same number of rows as keys (the columns are checked by the compiler).
        assert_eq!(TABLE.len(), Key::ALL.len());
        for &key in Key::ALL {
            let reference = placeholders(tr_in(key, Lang::En));
            for lang in Lang::ALL {
                let t = tr_in(key, lang);
                assert!(!t.trim().is_empty(), "{key:?} is empty in {}", lang.code());
                assert_eq!(placeholders(t), reference, "{key:?}: placeholders differ in {}", lang.code());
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
        let s = fill_template("{a} e {b} {c} {", &[("a", &1), ("b", &"due")]);
        assert_eq!(s, "1 e due {c} {");
        assert_eq!(tr_in(Key::NoLibraryOpen, Lang::It), "Nessuna libreria aperta");
        assert_eq!(fill_template(tr_in(Key::EditorNotInstalled, Lang::En), &[("editor", &"darktable")]), "darktable is not installed");
    }
}
