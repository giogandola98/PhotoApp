# PhotoApp

Libreria foto veloce e compatta per **macOS, Windows e Linux**, pensata come
sostituto di Apple Foto.

## Cosa fa

- **Import** di cartelle/dischi e della **libreria di Apple Foto** (originali,
  HEIC, video, Live Photo, RAW+JPEG, versioni modificate, preferiti, nascosti,
  album e cartelle, GPS, titoli e didascalie). La libreria di Apple Foto viene
  solo letta, mai modificata. Ripetere l'import aggiunge solo ciò che manca.
- **Storage compatto e sicuro**: ogni originale è salvato una sola volta
  (deduplica per contenuto, hash BLAKE3). Quando conviene viene compresso
  *lossless* e la compressione è accettata solo se la decompressione ridà
  **esattamente gli stessi byte**. L'export restituisce l'originale identico.
- **Album senza duplicati**: un album contiene solo riferimenti.
- **Preferiti** con un clic sul cuore di ogni miniatura.
- **Eliminati di recente**: gli elementi eliminati restano 30 giorni, poi
  vengono cancellati davvero e lo spazio si libera (o subito con *Svuota
  cestino*). Ciò che elimini definitivamente non torna con un nuovo import da
  Apple Foto.
- **Verifica di integrità**: ricontrolla che ogni originale sia ancora
  identico bit per bit a quello importato (menu *Importa*), distingue i file
  rovinati da quelli illeggibili (disco, file mancante) e salva un resoconto
  completo in `logs/`. Un originale rovinato si ripara reimportando la sua
  sorgente.
- **Backup del catalogo**: in automatico all'apertura se l'ultimo ha più di
  24 ore e il catalogo da allora è cambiato (se ne tengono 3); di sicurezza
  prima di un import, di un aggiornamento del formato e di un ripristino (se
  ne tengono i 2 più recenti per tipo); manuali quando vuoi (mai eliminati).
  Prima di un import piccolo (fino a 20 file) la copia si salta se c'è un
  backup automatico delle ultime 24 ore e il catalogo non è cambiato da
  allora. Se i backup automatici non riescono e non ce n'è uno riuscito
  negli ultimi 3 giorni (o non ce n'è nessuno), l'app avvisa.
  Contengono **solo il catalogo** (`library.db`: album, preferiti, modifiche,
  metadati), mai gli originali né le cache: per gli originali serve un backup
  del disco (Time Machine, copia della cartella `.photoapp`). Ripristinare un
  catalogo non riporta indietro gli originali eliminati definitivamente.
- **Mappa a globo** con le foto raggruppate per luogo (MapLibre + OpenFreeMap).
- **Editing non distruttivo**: esposizione, contrasto, alte luci/ombre,
  bianchi/neri, temperatura/tinta, saturazione, vividezza, vignettatura,
  rotazione. Per lo sviluppo RAW avanzato si apre la foto in **darktable** o
  **RawTherapee** (gratuiti), senza toccare l'originale.
- **Formati**: JPEG, PNG, TIFF, WebP, GIF, BMP, HEIC/HEIF, AVIF, RAW
  (CR2, CR3, NEF, ARW, DNG, RAF, ORF, RW2, PEF, …), video (MOV, MP4, …).

## La libreria

È una cartella `*.photoapp` autosufficiente, spostabile anche su un disco esterno:

```
Foto.photoapp/
  library.db            catalogo (SQLite)
  originals/ab/<hash>   originali
  cache/                miniature e anteprime (rigenerabili, si possono cancellare)
  edits/<id>/           copie di lavoro e file di modifiche di darktable/RawTherapee
  backups/              backup del solo catalogo (mai originali né cache)
  logs/                 resoconti di import e verifiche
  library.lock          chi ha la libreria aperta (una sola app alla volta)
```

Fino alla 0.1.4 le copie per gli editor esterni stavano in `cache/edit/`:
all'apertura vengono spostate in `edits/` (la cache resta tutta cancellabile).
Il registro dell'app (`app.log`, ruota da solo a 1 MB × 3) è nella cartella
dei log di sistema dell'app.

## Installazione (build non firmate)

Scarica il pacchetto dalla pagina *Releases*.

- **macOS** (11 o successivo): l'app non è firmata da Apple. Al primo avvio
  clic destro sull'app → *Apri* → *Apri*. Se macOS dice che è «danneggiata»,
  esegui `xattr -dr com.apple.quarantine /Applications/PhotoApp.app`.
  Per importare da Apple Foto concedi a PhotoApp l'*Accesso completo al disco*
  (Impostazioni di Sistema → Privacy e sicurezza).
- **Windows**: SmartScreen → *Ulteriori informazioni* → *Esegui comunque*.
- **Linux**: `.AppImage`, `.deb` o `.rpm`.

Le foto HEIC/HEIF si aprono ovunque con il decodificatore integrato, senza
programmi esterni. Miniature dei video (e delle foto AVIF): su macOS
funzionano da sole (Quick Look e sips di sistema); su Windows/Linux serve
`ffmpeg` nel PATH. La riproduzione dei video HEVC (iPhone) dipende dal sistema:
su Windows serve l'estensione «HEVC Video Extensions», su Linux i plugin
GStreamer.

La mappa usa le tessere online di [OpenFreeMap](https://openfreemap.org): le
foto non lasciano mai il computer, solo le richieste delle tessere.

## Sviluppo

Requisiti: Rust stabile, Node 20+.

```sh
npm install
npm run tauri dev        # app in sviluppo
cargo test -p photocore  # test del motore
cargo run -p photocore --release --bin photoctl -- Prova.photoapp import ~/Immagini
```

Per pubblicare una release: `git tag vX.Y.Z && git push --tags` (vedi
`.github/workflows/release.yml`).
