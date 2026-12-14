# PhotoApp v0.1.6–0.1.17 — piano di implementazione

## Sottorelease (deciso dall'utente il 2026-12-13)

Il piano non esce più tutto insieme: ogni gruppo di fasi è una release a sé,
per pubblicare prima. Ogni sottorelease passa dalla full review obbligatoria
(vedi `CLAUDE.md`) prima del tag.

| Release | Contenuto | Fasi (sezione 12) |
|---|---|---|
| 0.1.6 | Catalogo v5, menu Opzioni nativo su tutte le piattaforme, `JobRegistry`; copia di sicurezza su cartella (disco esterno, NAS, cartella cloud) | 1, 2 |
| 0.1.7 | Correzione della copia su cartella: un originale eliminato resta finché un catalogo conservato lo cita (vedi 2.13) | — |
| 0.1.8 | Copia di sicurezza remota su S3 (AWS, B2, R2, Wasabi, MinIO), cifratura accesa di default, portachiavi, ripristino guidato, cartella locale cifrata | 3a |
| 0.1.9 | Correzione: le voci di menu che aprono un altro menu (es. "Aggiungi ad album" dal tasto destro sulla griglia) non facevano niente; menu usabili da tastiera; stessa posizione per più foto scelte (es. una raffica), anticipata dalla modifica di più foto della 0.1.13 | — |
| 0.1.10 | Miglioramento automatico ("bacchetta magica") nell'editor, per RAW e JPEG: regolazioni calcolate dalla foto e modificabili, anche su più foto scelte (sezione 14) | — |
| 0.1.11 | Copia di sicurezza su SFTP | 3b |
| 0.1.12 | Immich: import una tantum, sincronizzazione continua, Immich come destinazione della copia (sezione 13) | 3c |
| 0.1.13 | Modifica di più foto insieme con annulla; stelline e parole chiave (XMP) | 4, 5 |
| 0.1.14 | Album smart; pipeline di analisi comune, doppioni e foto simili | 6, 7 |
| 0.1.15 | Ricerca per contenuto (CLIP locale) | 8 |
| 0.1.16 | Import diretto da iPhone e fotocamere | 9 |
| 0.1.17 | Ricordi e viaggi; accessibilità (sezione 11) | 10 |

Aggiornato il 2026-12-14 dopo la review del piano (architect, planner,
security-reviewer): la vecchia 0.1.7 è divisa in S3 (0.1.8) e SFTP (0.1.11),
la 0.1.7 è la correzione della copia su cartella e le release successive
slittano di due posizioni. FTP/FTPS esce dal piano (eventualmente più avanti,
solo FTPS o FTP con cifratura obbligatoria).

Aggiornato di nuovo il 2026-12-14: l'utente vuole **Immich** in tutte e tre le
forme (import una tantum, sincronizzazione continua, Immich come destinazione
della copia). Diventa la 0.1.12, subito dopo SFTP perché riusa il motore
remoto, il portachiavi e la gestione dei segreti; le release successive
slittano di una posizione.

Aggiornato il 2026-12-14 dopo la pubblicazione della 0.1.8: una correzione
urgente del menu contestuale esce come 0.1.9 (le versioni hanno tre numeri,
quindi niente 0.1.8.1); SFTP diventa la 0.1.10 e le release successive
slittano di una posizione.

Aggiornato ancora il 2026-12-14: l'utente vuole subito il miglioramento
automatico ("bacchetta magica"). Diventa la 0.1.10, dopo la correzione del
menu; SFTP passa alla 0.1.11, Immich alla 0.1.12 e le release successive
slittano di una posizione.

La migrazione v5 esce con la 0.1.6 e contiene già le colonne e le tabelle di
tutte le release successive: resta congelata, le correzioni vanno in una v6.
L'import da dispositivo su Windows (WPD), prima previsto per la 0.1.7, va
dopo la 0.1.16.

Piano scritto con Fable il 2026-12-11 sul codice v0.1.4 + lavoro v0.1.5. Dimensioni di
crate e modelli sono stime: vanno confermate negli spike indicati.

## Decisioni prese

| Domanda | Decisione |
|---|---|
| Forma del rilascio | Sottorelease 0.1.6–0.1.17 (vedi sopra); ognuna solo dopo la full review obbligatoria (vedi `CLAUDE.md`) |
| Backup solo con l'app aperta | Sì, con avvisi quando la copia è vecchia |
| Rilettura di verifica per SFTP/FTPS | Attiva di default, con l'opzione "fidati del trasferimento (più veloce)"; FTP in chiaro sempre riletto |
| Import da dispositivo su Windows (WPD) | Rinviato a dopo la 0.1.16. Nella 0.1.6: volumi con DCIM ovunque, iPhone diretto su macOS, gvfs su Linux |
| XMP all'export | `dc:subject` = parole chiave vere; album come `Albums|<nome>` con opzione (attiva per Esporta libreria); preferiti come 5 stelle solo se rating 0 e opzione attiva |
| Modello per la ricerca | CLIP ViT-B/32 + text tower multilingue (int8 se lo spike lo consente), su `tract`, con `candle` come ripiego |
| Richieste del Portachiavi dopo ogni aggiornamento (firma ad-hoc) | Accettate e documentate |
| Fuori dalla 0.1.6 | Presentazione, ritaglio video, firma Apple |

## 0. Stato di partenza

- **Catalogo** (`crates/photocore/src/db.rs`):
  - `SCHEMA_VERSION = 4`; `MIGRATIONS` è una lista solo in aggiunta, eseguita dentro un unico `atomic`.
  - Prima di migrare si fa il backup `prima-della-vN`, dopo si esegue `VACUUM`; un catalogo più nuovo della build viene rifiutato.
  - `Db.conn` è privato.
- **Library**:
  - un writer e tre reader;
  - `store_gate` è un RwLock: l'import lo prende condiviso, la purge esclusivo.
- **Blob store**: indirizzato per BLAKE3 dei byte originali; codec `raw`, `zstd` o `jxl`.
- **Analisi volti**: `Library::scan_faces` è il modello per l'indicizzazione in background (lotti, metà dei core, versione in `assets.faces_ver`).
- **Download dei modelli**: `src-tauri/src/faces.rs`, bloccati con BLAKE3, oggi tutto in memoria con limite di 64 MB.
- **Shell**:
  - `AppState` ha un atomic per ogni lavoro;
  - `maintenance()` gira all'apertura;
  - il menu nativo è solo macOS e ha un'unica voce custom.
- **Frontend**:
  - `main.ts` è grande; `importMenu()` mescola import, verifica, export, backup e aggiornamenti;
  - le viste seguono il modello di `People`;
  - nel record da 16 byte della griglia sono liberi il byte 15 e i bit dei flag 4–7.
- **Regolazioni**: una stringa JSON per asset. `set_taken_at` e `set_location` lavorano già su più foto.
- **XMP**: scritto solo all'export, mai letto.
- **CI**: esegue `cargo audit`, quindi ogni nuovo crate deve passarlo.

Nella v0.1.5 `SCHEMA_VERSION` resta 4 (le tabelle `damaged` e `pending_deletes` sono nello schema base): la prossima migrazione è la v5.

## 1. Decisioni trasversali

### 1.1 Una sola migrazione v5, congelata, fatta per prima
- **`assets`**: nuove colonne `rating`, `phash`, `analysis_ver`, `place_id`, `country`.
- **`albums`**: nuova colonna `rules` (NULL = album normale).
- **Nuove tabelle**: `keywords`, `asset_keywords`, `dup_ignored`, `undo_log`, `memories`, `memory_assets`.
- **Ricerca**: `assets_fts` ricreata con la colonna `keywords` e i trigger nuovi.
- **Indici**:
  - parziale su `rating > 0`;
  - `asset_keywords(keyword_id, asset_id)`;
  - `assets(place_id)`.
- **`meta.library_id`** (UUID): impostato all'apertura se manca.
- **Regola**: una volta fatto il merge, la v5 non si tocca più; le correzioni vanno in v6. Il downgrade si fa con il backup `prima-della-v5`.

### 1.2 Punti di aggancio, per non far collidere gli agenti
- **`db.rs`**: `conn` diventa `pub(crate)`; le query di ogni funzione vivono nel proprio modulo (`keywords.rs`, `smart.rs`, `undo.rs`, `dupes.rs`, `memories.rs`).
- **`src-tauri`**:
  - un modulo di comandi per ogni funzione;
  - righe già predisposte in `generate_handler!`;
  - `AppState.jobs: JobRegistry` per i lavori in background: backup, analisi, import da dispositivo.
- **i18n**: sezioni predisposte con prefissi riservati: `bk.`, `opt.`, `batch.`, `dup.`, `smart.`, `search.`, `kw.`, `dev.`, `mem.`.
- **Frontend**:
  - varianti di `View`: `smart`, `duplicates`, `memories`, `memory`;
  - un registro delle sezioni della barra laterale;
  - l'evento generico `menu-action`.

### 1.3 Gli indici rigenerabili stanno fuori dal catalogo
Restano fuori dai backup del catalogo, sono indicizzati per hash e quindi non si sfasano dopo un ripristino:
- `<libreria>/backup/state.db`: stato della copia di sicurezza;
- `<libreria>/index/search.db`: vettori CLIP.

### 1.4 Una sola pipeline di analisi
`scan_faces` diventa `analysis.rs`: ogni foto si decodifica una volta sola, poi girano i passaggi attivi (volti, pHash, luogo, CLIP), ognuno con il proprio marcatore di versione.

## 2. Funzione 1 — Copia di sicurezza (priorità massima)

### 2.1 Come è organizzata la destinazione
**A. Specchio**: cartella locale non cifrata. La copia è una libreria apribile `<dest>/<Nome>.photoapp/` con:
- `originals/`: i byte memorizzati, identici a quelli locali;
- `library.db`: snapshot sostituito solo a fine giro;
- `backups/`: snapshot datati;
- `edits/`: solo le copie di lavoro modificate;
- `photoapp-backup.json`: il marcatore.

Restano fuori cache, log e indici.

**B. Repository**: S3 e cartella cifrata (0.1.8), SFTP (0.1.11); FTP e FTPS fuori dal piano:
- `photoapp-backup.json`: il manifesto;
- `blobs/ab/<nome>`: i blob, cifrati se richiesto;
- `catalog/library-<UTC>.db.zst[.age]`: gli snapshot del catalogo;
- `index/<utc>.idx.zst[.age]`: hash, codec, dimensioni, hash dei byte caricati, registro delle eliminazioni.

### 2.2 Stato e configurazione
- **`backup/state.db`** contiene le tabelle `destinations`, `objects` (stato per blob), `runs` e `multipart`. È una cache della destinazione: con "adotta copia esistente" si ricostruisce senza ricaricare nulla.
- **Segreti**: solo nel portachiavi del sistema, una voce per destinazione.
- **Lo specchio esclude `backup/`**, quindi una copia aperta come libreria non può fare backup di se stessa.

### 2.3 Motore
Nuovo crate `crates/photobackup`, con API sincrona; S3 e SFTP usano internamente tokio. Trait `Remote` con `probe`, `stat`, `put_atomic`, `get`, `list`, `delete`, `rename`. Implementazioni: `fs` e `s3` (0.1.8), `sftp` (0.1.11), più un finto backend con iniezione di guasti per i test.

Un giro di copia:
1. **Verifica della destinazione**: il marcatore o manifesto deve avere l'id destinazione e il `library_id` attesi. Un percorso che semplicemente esiste non viene mai scritto. Se l'ultimo a scrivere non siamo noi, ci si ferma e si chiede se subentrare.
2. **Snapshot del catalogo** con l'API di backup online e `integrity_check`. Se fallisce, il giro si interrompe.
3. **Caricamento immediato dello snapshot** con `complete: false`.
4. **Lista del lavoro**: i blob dello snapshot meno quelli già `done`, dai più recenti.
5. **Per ogni blob**, con `store_gate` condiviso solo durante la lettura:
   - verifica della sorgente (il BLAKE3 dei byte decodificati deve coincidere con il nome; altrimenti va in `damaged` e non si carica);
   - caricamento su nome temporaneo, poi rinomina atomica o PUT;
   - verifica della copia:
     - fs: rilettura con `F_NOCACHE`;
     - S3: `Content-MD5` più HEAD;
     - FTP e SFTP: rilettura;
   - registrazione come fatto solo dopo la verifica.
6. **Chiusura**: snapshot finale e indice, poi il manifesto con `complete: true` per ultimo. Nello specchio, `library.db` si sostituisce solo qui.
7. **Eliminazioni**: vedi 2.5.
8. **Conservazione degli snapshot del catalogo**: uno al giorno per 7 giorni, poi uno a settimana per 6 settimane.

Ripresa e convivenza con gli altri lavori:
- lo stato è per singolo blob, quindi la copia riprende da dove si era fermata;
- S3 usa il multipart sopra i 16 MiB (una parte); la ripresa delle parti è rimandata;
- FTP e SFTP ricominciano solo il file in corso;
- lavora su uno snapshot, quindi convive con import, verifica ed export;
- si ferma prima di un cambio libreria o di un ripristino;
- alla chiusura dell'app si annulla senza chiedere conferma, perché riprende da sola.

### 2.4 Pianificazione e stato
- **Quando parte**:
  - dopo `maintenance()`;
  - dopo ogni import;
  - ogni 15 minuti;
  - quando la destinazione torna raggiungibile (controllo leggero ogni 60 secondi).
- Le destinazioni si copiano una alla volta, con attesa esponenziale dopo un errore.
- **Stato per destinazione**: ultima riuscita, ultimo errore, quanto resta da copiare, livello di "vecchiaia" (oltre 7 giorni avviso, oltre 30 allarme).
- **Dove si vede**: nelle impostazioni, in una riga disabilitata del menu Opzioni e in un avviso in fondo alla barra laterale.

### 2.5 Propagazione delle eliminazioni
- **Registro**: un blob che non è più nel catalogo riceve `missing_since`. Dopo 30 giorni viene cancellato dalla destinazione; se ricompare, il segno si toglie. Il registro sta anche nell'indice sulla destinazione.
- **Protezione contro le cancellazioni di massa**: se un giro segnerebbe più del 5% dei blob (soglia con minimo 5 e massimo 500), non segna nulla e chiede conferma esplicita.
- **Mai eliminazioni** in un giro con il catalogo non integro o con originali danneggiati.

### 2.6 Cartelle sincronizzate dal cloud
- **Rilevamento**:
  - **macOS**: `~/Library/CloudStorage/`, `~/Library/Mobile Documents/`, `~/Dropbox`, `~/OneDrive*`, oppure il flag `SF_DATALESS`;
  - **Windows**: radici OneDrive, Dropbox, iCloud, oppure `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`/`OFFLINE`;
  - **Linux**: dal nome della cartella.
- C'è anche una casella per attivarlo o toglierlo a mano.
- **Modalità cloud**:
  - ogni file si rilegge una volta sola, subito dopo averlo scritto;
  - in seguito si controlla solo con `stat`;
  - "Verifica copia" è disattivata, con la spiegazione del perché;
  - si sconsiglia di aprire la copia direttamente da lì.

### 2.7 Cifratura
- **Accesa di default** sulle destinazioni remote (vedi 2.13); la cartella cifrata lo è sempre.
- **Formato `age`**:
  - un'identità X25519 per destinazione;
  - l'identità sta in `keys/identity.age`, protetta con scrypt dalla password, separata dal manifesto;
  - i backup automatici non chiedono la password;
  - i file si possono aprire anche con `age` o `rage`, senza PhotoApp.
- **Nomi degli oggetti**: `keyed_blake3(name_key, hash)`, così da fuori non si capisce quali foto ci sono. Le dimensioni dei file restano visibili.
- **Configurazione**:
  - password inserita due volte;
  - casella obbligatoria "se perdo la password perdo la copia";
  - "Salva chiave di recupero…";
  - prova di decifratura prima del primo caricamento.
- **Una cartella locale cifrata** usa il formato repository, quindi non è una libreria apribile.

### 2.8 Ripristino da copia di sicurezza
- **Passaggi della procedura guidata** (da Opzioni e dalla schermata iniziale):
  1. scegli la destinazione;
  2. inserisci password o chiave di recupero;
  3. scegli lo snapshot;
  4. scegli una cartella nuova e vuota, con controllo dello spazio;
  5. il download riprende da dove si è fermato;
  6. verifica completa;
  7. apertura e resoconto.
- Non scrive mai dentro una libreria esistente.
- **Se si apre uno specchio come libreria**, PhotoApp avvisa e lo "stacca" (nuovo `library_id`): da quel momento il motore non ci scrive più.

### 2.9 Crate
| Scopo | Scelta | Note |
|---|---|---|
| S3 | `rusty-s3` + `reqwest` già presente (rustls) | firma senza I/O, multipart, endpoint personalizzati |
| FTP/FTPS | `suppaftp`, API sincrona, rustls | Rust puro |
| SFTP | `russh` + `russh-sftp`, backend ring | Rust puro. Controllare `rsa` (RUSTSEC-2023-0071) con `cargo audit`; le chiavi host si fidano al primo uso e un cambio blocca |
| Portachiavi | `keyring` v3, nativo su macOS e Windows, Secret Service su Linux | su Linux senza Secret Service la destinazione non si aggiunge (errore chiaro), mai un segreto in chiaro su file |
| Cifratura | `age` | formato standard e rivisto |
| Checksum | `md-5` | per `Content-MD5` |

Aumento stimato dell'app: circa 5–7 MB. Va misurato.

### 2.10 Interfaccia
`src/backup.ts` contiene:
- **elenco delle destinazioni** con il loro stato;
- **procedura guidata**: tipo, connessione (con preset per AWS, B2, Wasabi, R2; MinIO tramite "altro", con indirizzi a percorso), prova di connessione, cifratura e opzioni;
- **azioni**: copia ora, pausa, rimuovi (rimuovere una destinazione non cancella mai i dati remoti); il ripristino è una procedura a parte (0.1.8); "verifica copia" rimandata;
- **avanzamento** dall'evento `backup-progress` nella barra laterale.

### 2.11 Rischi e come vengono evitati
- **Originali corrotti**: verifica della sorgente prima di caricare; i blob sono immutabili.
- **Cancellazioni a cascata**: 30 giorni di attesa, protezione contro le cancellazioni di massa, controllo di integrità.
- **Disco sbagliato**: serve il marcatore con gli id.
- **Due Mac sulla stessa destinazione**: subentro solo esplicito.
- **Copie parziali**: nomi temporanei, il manifesto come ultimo passo, il flag `complete`.
- **File del cloud riscaricati**: in modalità cloud ogni file nuovo si rilegge una volta; i file già presenti si fidano della dimensione.
- **Credenziali**: solo nel portachiavi, mai nei log.

### 2.12 Test
- **Backend finto con guasti**: interruzione e ripresa a ogni passo, scrittura corrotta, upload troncato, destinazione che sparisce, protezione dalle cancellazioni di massa, tempi di attesa, adozione, subentro.
- **fs**: lo specchio si apre e supera `verify_originals`.
- **Server veri nella CI Linux**: MinIO, SFTP e FTP in container.
- **Cifratura**: andata e ritorno, password sbagliata, compatibilità con la CLI `age`.
- **Ripristino**: andata e ritorno con confronto byte per byte, ripresa dopo interruzione.
- **Modalità cloud**: verificare che non apra file in lettura.
- **`photoctl`**: comandi `backup` e `restore`.

Stima: circa 20 giorni.

### 2.13 Correzioni dopo la review del piano (2026-12-14)

Valgono sopra quanto scritto nelle sezioni 2.1–2.12, che erano basate sul
codice della 0.1.4.

**Copia su cartella (0.1.7).** Gli originali spariti si eliminavano dopo 30
giorni, ma i cataloghi conservati in `backups/` restano fino a 7 settimane: un
catalogo vecchio poteva citare originali già tolti dalla copia. Ora un
originale si elimina solo dopo 30 giorni e solo se è sparito prima del
catalogo conservato più vecchio.

**Motore.**
- Prima dei backend si ristruttura il motore attorno a un `Layout`
  (specchio o repository: nomi, marcatore o manifesto, chiusura) e a una
  trasformazione dei byte (nessuna, zstd, age). Hash in chiaro e hash dei
  byte inviati restano distinti. I test dello specchio non devono cambiare.
- `Remote::put` riceve una sorgente di lunghezza nota e riapribile, per
  riprovare un PUT o una parte e calcolare `Content-MD5` prima dell'invio.
- Verifica dichiarata dal backend: su S3 `Content-MD5` per PUT e parti più
  `HEAD` (dimensione ed ETag calcolato in locale), senza riscaricare; rilettura
  completa solo in "Verifica copia" e nel ripristino.
- Il manifesto del repository ha un nome proprio
  (`photoapp-repository.json`), distinto dal marcatore dello specchio.
- Tutto ciò che si scrive sulla destinazione è immutabile: blob, cataloghi,
  indici e manifesti numerati (`manifest/<seq>.json`, vince il più alto;
  `If-None-Match: *` dove il servizio lo supporta: da fare).
- `state.db` passa a v2 con migrazioni a passi (`user_version`): tabella
  `multipart`, riferimento al portachiavi, chiave pubblica fissata.
- `photobackup` usa `reqwest` bloccante o un runtime privato, mai dentro un
  comando Tauri asincrono.

**Sicurezza.**
- *Autenticità*: chiave pubblica age, `name_key` e parametri KDF si fissano in
  locale alla configurazione e non si rileggono dal manifesto remoto; un
  cambio blocca la copia. Manifesto e indici sono autenticati (MAC con una
  chiave derivata dall'identità) e numerati, così un rollback si nota.
  Parametri scrypt sotto una soglia minima sono rifiutati.
- *Cifratura*: accesa di default sulle destinazioni remote, spegnibile solo
  con una scelta esplicita. I giri automatici cifrano con la sola chiave
  pubblica; la password serve solo per ripristino e verifica completa.
  Chiave di recupero = identità age completa, salvata su file e riletta per
  controllo (reinserirla per conferma: da fare).
  Identità protetta anche in `keys/identity.age`, separata dal manifesto.
- *Ripristino da una destinazione ostile*: catalogo aperto in sola lettura con
  `trusted_schema=OFF`, `integrity_check` e schema atteso (niente trigger,
  viste o tabelle virtuali sconosciute); nomi solo `[0-9a-f]{64}`; tetti alla
  dimensione decompressa e confronto con l'indice; BLAKE3 di ogni blob.
  Il ripristino copia sempre in una cartella nuova, anche dallo specchio.
- *Destinazione compromessa*: rilevare versioning od Object Lock sul bucket e
  avvisare se mancano; documentare una policy IAM senza `DeleteObject`;
  non sovrascrivere mai un oggetto esistente.
- *Segreti*: passano solo dall'interfaccia a Rust e non tornano mai indietro
  (`has_secret` nelle letture non ancora fatto); tipi che non si stampano e si
  azzerano; errori ripuliti da URL firmati, credenziali e query string prima
  di `last_error` e dei log, con un test dedicato. Niente redirect verso
  endpoint personalizzati.
- *Linux senza Secret Service*: la destinazione non si aggiunge, con un
  errore chiaro; mai un file in chiaro.
- *SFTP (0.1.11)*: impronta della chiave del server mostrata e confermata al
  primo collegamento, cambio bloccante; eccezione per RUSTSEC-2023-0071
  motivata in `cargo audit` oppure `russh` senza RSA.

**Rimandati.** Ripresa multipart dei file cifrati (per ora si ricomincia il
file), compattazione automatica dell'indice, rilettura a campione programmata.

**Rimandati dalla review della 0.1.8** (rischio medio o basso, da fare nelle
prossime sottorelease):
- adozione degli oggetti cifrati dopo uno stato perso: confrontarli con
  l'indice autenticato invece di fidarsi della dimensione;
- manifesto più recente illeggibile: ripiegare sul più recente valido;
- impronta di `keys/identity.age` nella configurazione locale e nel
  manifesto, controllata ogni giorno;
- caricamenti multipart rimasti a metà dopo un arresto: annullarli
  all'inizio del giro;
- portachiavi: account con un identificativo d'installazione (librerie
  duplicate condividono gli id delle destinazioni);
- una libreria con un ripristino non finito (`.photoapp-restore/`) si
  rifiuta o si segnala all'apertura;
- testo "bucket protetto": Object Lock senza conservazione predefinita non
  protegge; verificare anche la conservazione;
- avviso se la chiave di recupero si salva in una cartella sincronizzata o
  nella destinazione stessa;
- prestazioni: caricamenti in parallelo, fsync raggruppati, indice in
  streaming.

## 3. Funzione 2 — Menu Opzioni
- **Menu nativo** su tutte le piattaforme:
  - macOS: la struttura attuale più Opzioni;
  - Windows e Linux: File, Opzioni, Aiuto.
- **Voci di Opzioni**:
  - Verifica libreria…
  - Backup del catalogo…
  - Esporta libreria…
  - Cerca originali non collegati…
  - separatore
  - Copia di sicurezza…
  - Copia ora
  - riga di stato, disabilitata
  - Ripristina da copia di sicurezza…
- **Altre posizioni**:
  - "Controlla aggiornamenti…" va nel menu dell'app su macOS e in Aiuto altrove;
  - Esporta libreria esce da File.
- **Eventi**: ogni voce emette `menu-action` con il suo id.
- **Annulla/Ripeti personalizzati**, per la funzione 3. Nei campi di testo si usa l'annulla del webview.
- **Pulsante Importa**: restano solo "Cartella o disco…", "Libreria di Foto Apple…" e i dispositivi.
- **Test**: ogni id del menu ha un gestore nel frontend.

Stima: 3 giorni, compresi i punti di aggancio e la v5.

## 4. Funzione 3 — Modifica di più foto insieme (come Lightroom)
- **Schema**: `undo_log`, con payload JSON compresso zstd; si tengono gli ultimi 30.
- **`apply_adjustments(ids, source_json, groups)`**: unione a livello di valori JSON, le chiavi sconosciute restano. Gruppi:
  - Luce
  - Bilanciamento del bianco
  - Colore
  - Effetti
  - Rotazione/specchio
  - Raddrizza
  - Ritaglio
- **Rotazione**: `rotate(ids, ±90)`, con la stessa matematica di ritaglio del visore, spostata in un'unica funzione Rust testata.
- **Data, ora e luogo**: usano le funzioni esistenti (la stessa posizione per più foto c'è già dalla 0.1.9, dal menu del tasto destro).
- **Transazioni**: ogni operazione sta in una transazione con la sua voce di annullamento.
- **Video**: esclusi e contati nel risultato.
- **Annulla e ripeti**: ripristinano solo dove il valore attuale è ancora quello registrato.
- **Frontend**:
  - copia regolazioni con Cmd/Ctrl+Shift+C;
  - "Incolla…" con caselle per gruppo (la geometria è deselezionata di default);
  - "Sincronizza da questa foto";
  - rotazione di più foto insieme;
  - "Annulla <operazione>" nel menu Modifica e un toast con Annulla;
  - conferma sopra le 50 foto.

Stima: 5 giorni.

## 5. Funzione 4 — Doppioni e foto simili
- **pHash** (DCT 32×32) e dHash scritti da noi, calcolati sulla decodifica non modificata. La ricerca è a bande, seguita dalla distanza di Hamming esatta.
- **Categorie**:
  - "Stessa foto, file diverso": Hamming ≤ 4 e stesse proporzioni;
  - "Raffiche e quasi identiche": stessa fotocamera, pochi secondi di distanza, Hamming ≤ 12, oppure coseno CLIP ≥ 0,93.
- **Esclusi** le coppie RAW+JPEG e i componenti delle Live Photo.
- **Quale tenere, suggerito**:
  - risoluzione più alta;
  - poi quella con modifiche, stelline, preferito o album;
  - poi il file più grande;
  - poi quella importata prima.
- **`resolve`**: unisce album, parole chiave, preferito e stelline nella foto tenuta, poi manda le altre **nel cestino**. Mai eliminazione diretta.
- **Interfaccia**:
  - gruppi affiancati con la foto da tenere selezionabile;
  - "Tieni tutte";
  - lo spazio che si libererà;
  - "accetta i suggerimenti" solo per la categoria più sicura.

Stima: 5 giorni, più 2 per la pipeline condivisa.

## 6. Funzione 5 — Album smart
- **Schema**: `albums.rules` in JSON `{match: all|any, rules: [...]}`, con un livello di gruppi annidati.
- **Campi delle regole**:
  - date, anche relative;
  - preferito, tipo;
  - fotocamera, obiettivo;
  - persona, luogo (riquadro sulla mappa, poi città e paese);
  - stelline, parole chiave;
  - modificata, durata, ha posizione, tipo di file;
  - ISO, diaframma, focale;
  - testo;
  - appartenenza ad album, data di import.
- **Compilatore verso `WHERE`** con solo parametri collegati. Un campo sconosciuto dà un risultato vuoto con avviso.
- **Interfaccia**:
  - editor delle regole con il conteggio in tempo reale;
  - icona propria;
  - niente trascinamento sopra;
  - "Converti in album normale".

Stima: 4 giorni.

## 7. Funzione 6 — Ricerca per contenuto (locale)
- **Spike di 2 giorni** per scegliere il modello. Candidato preferito: CLIP ViT-B/32 + `clip-ViT-B-32-multilingual-v1` (MIT + Apache-2.0, circa 225 MB in int8). Alternative: SigLIP 2 o OpenCLIP XLM-R. Vanno confermati:
  - che giri in tract;
  - la qualità nelle 8 lingue;
  - la velocità;
  - la perdita con int8.
- **Download generalizzato** in `src-tauri/src/models.rs`:
  - scrive su disco in streaming con ripresa;
  - verifica BLAKE3;
  - scarica dalla release del progetto, con Hugging Face di riserva.
- **Indice** in `index/search.db`: circa 51 MB ogni 100.000 foto in int8. Non entra nei backup.
- **Indicizzazione**: un passaggio della pipeline comune, dalle foto più recenti, sospendibile.
- **Ricerca**: confronto diretto in memoria, in pochi millisecondi. "Trova simili" viene gratis.
- **Interfaccia**: prima i risultati per metadati, poi la sezione "Per contenuto".

Stima: 8 giorni più lo spike.

## 8. Funzione 7 — Stelline e parole chiave
- **Schema**:
  - `assets.rating` da 0 a 5;
  - `keywords` ad albero;
  - `asset_keywords`;
  - colonna FTS.
- **Gestione**: creazione, modifica, unione e rinomina; suggerimenti mentre scrivi; aggiunta e rimozione su più foto (con annulla).
- **Lettura XMP** con `quick-xml`:
  - file `name.xmp` e `name.ext.xmp` accanto alla foto;
  - se c'è tempo, anche l'XMP incorporato nel file;
  - campi `xmp:Rating`, `dc:subject`, `lr:hierarchicalSubject`, `dc:title`, `dc:description`;
  - un XMP rovinato non fa mai fallire l'import.
- **Foto Apple**: le parole chiave arrivano da `ZKEYWORD` e dalla tabella di collegamento, con le colonne trovate tramite `pragma_table_info`. Reimportando si aggiungono soltanto.
- **Scrittura XMP all'export**: rating, `dc:subject` piatto, `lr:hierarchicalSubject`. Gli originali non si toccano mai.
- **Interfaccia**:
  - stelline nel pannello Info e nella griglia (byte 15 del record);
  - tasti da 0 a 5;
  - parole chiave con suggerimenti;
  - gestore delle parole chiave;
  - filtri.

Stima: 5 giorni.

## 9. Funzione 8 — Import diretto da iPhone e fotocamere
- **Ovunque**: i volumi con una cartella DCIM compaiono nel menu Importa.
- **macOS**:
  - **Come**: ImageCaptureCore via `objc2-image-capture-core`; originali HEIC/HEVC non convertiti; Live Photo abbinate; `IMG_E` come versione modificata; `.AAE` ignorati; ProRAW conservato esatto.
  - **Foto già importate**: saltate senza scaricarle, tramite `source_map` con `device:<id>` e `percorso|dimensione|data`.
  - **Flusso**: lista, selezione, staging sul volume della libreria, `import_items`, pulizia dello staging.
  - **Limiti**: niente "elimina dal dispositivo"; le foto che stanno solo su iCloud non sono raggiungibili, e va detto.
- **Linux**: mount gvfs (`gphoto2:`, `mtp:`, `afc:`), senza garanzie.
- **Windows WPD**: dopo la 0.1.16.
- **File**: `src-tauri/src/devices/`, `src/devices.ts`.

Stima: 7,5 giorni.

## 10. Funzione 9 — Ricordi e viaggi
- **Schema**:
  - `assets.place_id`, `assets.country`;
  - `memories`, con chiave da giorno di inizio e luogo, così le modifiche dell'utente sopravvivono;
  - `memory_assets`.
- **Gazetteer offline**:
  - da GeoNames `cities15000`, con i nomi nelle 8 lingue, circa 2 MB;
  - licenza CC BY 4.0: va citato in Informazioni e nel README;
  - serve anche alla ricerca per luogo e alla regola "luogo" degli album smart.
- **Algoritmo**:
  - **Casa**: la zona dominante per anno.
  - **Viaggio**: giorni consecutivi a più di circa 75 km da casa; si aggiungono le foto senza GPS di quei giorni.
  - **Evento**: un gruppo fitto di foto a casa.
  - L'aggiornamento è incrementale dopo ogni import.
- **Titoli**: "Luogo, intervallo di date" con `Intl.DateTimeFormat.formatRange`.
- **Copertina**: la foto migliore, che l'utente può cambiare.
- **Interfaccia**: schede per anno; rinomina, cambia copertina, nascondi. Niente presentazione.

Stima: 6 giorni.

## 11. Accessibilità — lavori più grandi

Nella review prima della 0.1.5 sono state corrette le cose rapide (etichette, `aria-pressed`, `aria-current`, barre di avanzamento, visualizzatore come finestra modale, contrasti). Restano, da fare nella 0.1.6:
- **Griglia**: semantica `listbox`/`grid` con `aria-selected`, elemento attivo con `aria-activedescendant` (la griglia è virtualizzata: le celle fuori schermo non esistono), annuncio di posizione e totale.
- **Menu contestuali e del tema**: fatti nella 0.1.9 ruoli `menu`/`menuitem`, frecce, Inizio/Fine, Esc e Tab, fuoco che entra nel menu e torna dove era. Restano: apertura da tastiera (Maiusc+F10, tasto Menu, con il menu sulla cella a fuoco), `menuitemradio` per il tema, nome accessibile del menu e `aria-haspopup` sulle voci che aprono un altro menu.
- **Scelta della posizione sulla mappa**: coordinate scelte annunciate (regione live), campi latitudine/longitudine o "usa il centro della mappa" come alternativa da tastiera al clic, testi dei controlli di maplibre tradotti.
- **Ritaglio da tastiera**: riquadro e maniglie spostabili con le frecce (Maiusc per passi grandi), proporzione bloccata come col mouse, valori annunciati.
- **Mappa**: segnaposti raggiungibili con Tab e attivabili con Invio, con nome (luogo e numero di foto); alternativa a elenco per chi non usa la mappa.
- **Visualizzatore ingrandito**: con lo zoom attivo le frecce spostano la foto (Maiusc per passi grandi) invece di non fare nulla.
- **Scorciatoie di un solo tasto** (F, I, E, Canc…): limitate al visualizzatore e alla griglia con il fuoco, mai mentre un altro controllo lo ha; un'opzione per disattivarle (WCAG 2.1.4).

Stima: 4 giorni.

## 12. Fasi

| Fase | Contenuto | Dipende da | Giorni |
|---|---|---|---|
| 1 | Menu Opzioni, punti di aggancio, v5, `JobRegistry`, `menu-action` | v0.1.5 | 3 |
| 2 | Copia di sicurezza: motore, specchio, cartelle cloud, pianificazione, stato, attesa sulle eliminazioni, `photoctl backup` | 1 | 7 |
| 3a | Copia di sicurezza: ristrutturazione del motore, S3, cifratura, portachiavi, ripristino, cartella cifrata | 2 | 16 |
| 3b | Copia di sicurezza su SFTP | 3a | 3 |
| 3c | Immich: import, sincronizzazione, destinazione | 3a | 9 |
| 4 | Modifica di più foto e annulla | 1 | 5 |
| 5 | Stelline e parole chiave | 1 | 5 |
| 6 | Album smart | 1 (e 5 per stelline e parole chiave) | 4 |
| 7 | Pipeline di analisi, pHash, doppioni | 1 | 7 |
| 8 | Ricerca per contenuto | 7 | 10 |
| 9 | Import da dispositivo | 1 | 7,5 |
| 10 | Ricordi e gazetteer | 1 | 6 |

### Lavori in parallelo dopo la fase 1, file separati
- **B — Copia di sicurezza** (fasi 2–3): `crates/photobackup/**`, `src-tauri/src/backup.rs`, `src/backup.ts`.
- **I — Immich** (3c, dopo 3a): `crates/photoimmich/**`, `src-tauri/src/immich.rs`, `src/immich.ts`; la parte di destinazione è un backend di `photobackup`.
- **M — Metadati** (4 → 5 → 6): `photocore/src/{batch,undo,keywords,xmp,smart}.rs`, `export.rs`, `applephotos.rs`, `import.rs` (file XMP accanto alle foto), `src/{batch,keywords,smart}.ts`, `viewer.ts`, `grid.ts`.
- **A — Analisi** (7 → 8): `photocore/src/{analysis,dupes,clip}.rs`, `faces.rs`, la parte di scansione di `library.rs`, `src-tauri/src/{faces,models,analysis}.rs`, `src/{duplicates,search}.ts`.
- **D — Dispositivi** (9): `src-tauri/src/devices/**`, `src/devices.ts`.
- **T — Viaggi** (10): `photocore/src/{memories,places}.rs`, gazetteer, `src/memories.ts`.

Regole tra i lavori:
- **M e D** toccano entrambi `import.rs`: M cambia `ImportItem` per primo.
- **A** possiede la ricerca (`search.ts`, `Db::search`).
- **File condivisi** (`main.ts`, `lib.rs`, `i18n.rs`, `locales`): ognuno modifica solo la propria sezione predisposta.
- **Prove**: solo su copie di librerie di prova. Le build di sviluppo migrano a v5.

Prima della pubblicazione: full review con tutti gli agenti (vedi `CLAUDE.md`).

## 13. Funzione 10 — Immich (0.1.12)

L'utente ha un server Immich e vuole le tre forme insieme. Si usa solo l'API
pubblica di Immich (chiave API, mai la password dell'account) e si controlla la
versione del server (`GET /api/server/version`): sotto la minima supportata si
blocca con un messaggio chiaro, perché l'API cambia tra le versioni.

**Connessione (comune alle tre forme).**
- Indirizzo del server e chiave API; la chiave sta solo nel portachiavi, come
  i segreti delle destinazioni (sezione 2.13), e non torna mai all'interfaccia.
- HTTPS di default. HTTP solo per indirizzi di rete locale e con una scelta
  esplicita; certificato autofirmato accettato solo fissandone l'impronta
  (cambio bloccante, come per SFTP).
- Nessun redirect verso un altro host; errori ripuliti da chiave e query
  string prima dei log.
- Permessi minimi della chiave API documentati per ogni forma (lettura per
  l'import, caricamento per la destinazione).

**1. Import una tantum** (menu Importa → "Da Immich…").
- Elenco con `POST /api/search/metadata` a pagine; scelta di tutto, di uno o
  più album o di un intervallo di date.
- Scarica gli originali (`GET /api/assets/{id}/original`), mai le versioni
  ricodificate; Live Photo ricomposte dal `livePhotoVideoId`.
- Metadati di Immich riportati nel catalogo: preferiti, descrizione, data e
  posizione modificate, album (creati se mancano). Archiviate → nascoste.
- Ogni foto passa da `import_items` come un import da cartella: staging sul
  volume della libreria, verifica delta, backup temporaneo del catalogo.
- Doppioni saltati senza scaricarli: `source_map` con
  `immich:<id server>:<id asset>` e confronto con lo SHA-1 che Immich
  conserva per ogni asset.

**2. Sincronizzazione continua** (Immich → PhotoApp).
- Le foto caricate su Immich (per esempio dall'app del telefono) arrivano da
  sole in PhotoApp: giro incrementale con `updatedAfter` all'apertura, ogni
  15 minuti e quando il server torna raggiungibile, con lo stesso pianificatore
  della copia di sicurezza.
- Album scelti o tutta la libreria; le modifiche ai metadati fatte su Immich
  si applicano solo se in PhotoApp quel campo non è stato toccato dopo
  l'ultimo giro (altrimenti vince PhotoApp, senza chiedere).
- **Le eliminazioni su Immich non eliminano mai nulla in PhotoApp**: al
  massimo un elenco "eliminate su Immich" da rivedere a mano, che sposta nel
  cestino solo su conferma. Gli originali non si toccano mai.
- Stato (ultimo `updatedAt` visto, asset già importati) in un `immich/state.db`
  separato dal catalogo, come `backup/state.db`: ricostruibile, nessuna
  migrazione del catalogo (v5 resta congelata).

**3. Immich come destinazione** (PhotoApp → Immich).
- Nuovo backend della copia di sicurezza, ma con un layout proprio: Immich è
  una libreria, non un archivio di blob, quindi niente cifratura e niente
  ripristino completo del catalogo. Va detto chiaramente nella procedura
  guidata: è una copia consultabile, non sostituisce la copia su cartella o S3.
- Caricamento degli originali (`POST /api/assets`) con `deviceId` fisso della
  libreria e `deviceAssetId` = hash BLAKE3 del blob; prima
  `POST /api/assets/bulk-upload-check` con gli SHA-1 per saltare ciò che
  Immich ha già (anche se arrivato dal telefono).
- Verifica: lo SHA-1 restituito da Immich deve coincidere con quello locale.
- Metadati (data, posizione, descrizione, preferito) con `PUT /api/assets/{id}`;
  album creati e aggiornati; facoltativo: anche le versioni modificate come
  JPEG in un album "PhotoApp – modificate".
- Eliminazioni: stesse regole della sezione 2.5 (30 giorni, protezione contro
  le cancellazioni di massa) e solo nel cestino di Immich, mai definitive.
  Si eliminano solo asset caricati da PhotoApp (`deviceId` nostro).

**Anello tra sincronizzazione e destinazione.** Con entrambe attive una foto
non deve fare avanti e indietro: ciò che arriva da Immich ha già il suo
`immich:` in `source_map` e non viene ricaricato; ciò che PhotoApp carica ha il
nostro `deviceId` e la sincronizzazione lo salta.

**Test.** Server Immich in container nella CI Linux (docker compose ufficiale,
versione fissata): import, giri incrementali, ripresa dopo interruzione,
eliminazioni non propagate, anello evitato, chiave API mai nei log. Finto
server per i casi di errore (versione troppo vecchia, 401, redirect, TLS
cambiato).

**Crate.** Nuovo `crates/photoimmich` con client HTTP su `reqwest` (già
presente), tipi dell'API scritti a mano per la sola parte usata.

Stima: 9 giorni.

## 14. Funzione 11 — Miglioramento automatico, "bacchetta magica" (0.1.10)

Fatto nella 0.1.10. Le regolazioni si calcolano dalla foto e finiscono nei
normali cursori dell'editor, quindi restano modificabili e non distruttive;
gli originali non si toccano mai.

- **Calcolo** (`photocore::auto`): statistiche su circa 120 000 punti
  dell'immagine di base (la miniatura di base se c'è, altrimenti la stessa
  immagine da cui parte l'editor, ridotta), misurate con la stessa formula
  dei cursori (`edits::pixel`, identica allo shader WebGL). Si misura solo la
  parte che resta con rotazione, raddrizzamento e ritaglio.
- **Bilanciamento del bianco**: dominante misurata solo sui punti già quasi
  grigi così come sono (canali entro il 30% in lineare); senza abbastanza
  punti così (prato, fogliame, mare, tramonti) non si corregge niente. Si
  corregge quindi solo una dominante leggera, e in parte: una luce colorata
  forte è voluta e resta.
- **Esposizione**: cambia solo se la mediana è fuori da 0,36–0,6 (sotto si
  porta a 0,45, sopra si scurisce fino a 0,6), con un limite per non bruciare
  le luci; ±2 stop al massimo. Poi luci, ombre, bianchi, neri, contrasto e
  vividezza da percentili e dispersione, con limiti prudenti.
- **Nell'editor**: pulsante in cima al pannello; un secondo clic torna ai
  valori di prima.
- **Su più foto** (tasto destro sulla selezione): lavoro in sottofondo con
  avanzamento e Stop; per ogni foto luce e colore sostituiscono quelli salvati,
  ritaglio, rotazione e il resto restano. Si saltano video ed elementi nel
  cestino; regolazioni salvate illeggibili non si sovrascrivono. La scrittura
  è condizionata alla versione delle regolazioni (`adj_ver`): se l'editor
  salva nel frattempo, il calcolo si rifà con quelle nuove.
- Provato su foto vere non dell'utente (sfondi di macOS, anche scuriti o con
  dominante blu) prima della release.
