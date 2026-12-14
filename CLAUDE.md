# PhotoApp — regole di progetto

## Review obbligatoria prima di ogni pubblicazione

Dopo ogni feature e **prima di ogni pubblicazione** (tag, release, anche in
bozza) va fatta una **full code review completa** di quanto cambiato e del suo
impatto sul resto del progetto, sia sulla **sicurezza** sia sulla **qualità del
codice**. Usare tutti gli agenti di review disponibili, in parallelo, ognuno con
il diff e i file toccati:

- review indipendente con il modello Fable (agente general-purpose, `model: fable`):
  correttezza, sicurezza dei dati, differenze tra piattaforme (macOS/Windows/Linux);
- agenti ECC:
  - `ecc:security-reviewer`
  - `ecc:code-reviewer`
  - `ecc:rust-reviewer`
  - `ecc:typescript-reviewer`
  - `ecc:silent-failure-hunter`
  - `ecc:pr-test-analyzer`
  - `ecc:type-design-analyzer`
  - `ecc:performance-optimizer`, in sola analisi
  - `ecc:database-reviewer`, per schema, migrazioni e query SQLite
  - `ecc:a11y-architect`, se cambia l'interfaccia
  - `ecc:comment-analyzer`
  - più qualunque altro agente di review presente nella sessione;
- **tutti gli skill di review e sicurezza disponibili**:
  - `security-review`
  - `code-review` (a livello `high` o superiore)
  - `ecc:security-review`
  - `ecc:security-scan`
  - `ecc:code-review`
  - `ecc:rust-review`
  - `ecc:review-pr`
  - `ecc:orch-review`
  - `ecc:test-coverage`
  - `ecc:production-audit`
  - `ecc:web-perimeter-owasp-2025-audit`, per CSP, protocollo media e updater
  - `ecc:mcp-dependency-review`, se cambiano le dipendenze
  - più qualunque nuovo skill di review o sicurezza installato.

  La regola è "agenti, skill, tutto": in caso di dubbio uno strumento di review
  si usa, non si salta.

Ogni segnalazione va verificata sul codice prima di correggerla. Si pubblica
solo quando:

- i problemi alti e critici sono corretti;
- `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`,
  `npx tsc --noEmit` e `npm run check:i18n` sono verdi;
- la CI è verde su macOS, Windows e Linux.

## Risparmio token: Caveman

Il plugin Caveman (`caveman@caveman`, scope utente, da
github.com/JuliusBrussee/caveman) va usato in ogni sessione per ridurre il
consumo di token. I suoi hook lo attivano da soli in sessione e nei subagenti; se
non è attivo, attivarlo con `/caveman`.

- **Risposte all'utente:** in italiano, stile caveman: prima la risposta, niente
  preamboli né riassunti finali. Restano in frasi complete gli avvisi di
  sicurezza, le azioni irreversibili, le domande e le scelte da sottoporre
  all'utente.
- **Prompt e report dei subagenti:** brevi e densi. Ai revisori si chiedono
  risultati in forma compatta: gravità, file:riga, problema, correzione.
- **Mai in stile caveman** ciò che resta fuori dalla chat: codice, commenti,
  testi dell'app e traduzioni, README e documenti, messaggi di commit, note di
  rilascio, memoria.
- Non installare le altre parti di Caveman (proxy locale, "Auto", account cloud)
  senza chiedere all'utente.

## Altre regole

- Molti utenti hanno qui l'unica copia delle loro foto: la sicurezza dei dati
  viene prima di tutto. Gli originali non si modificano mai.
- Tutti i testi visibili passano dall'i18n, in 8 lingue (en, it, fr, de, es, pt,
  uk, ru): Rust in `crates/photocore/src/i18n.rs`, frontend in `src/locales/`.
- Commenti nel codice in italiano.
- Compilare con `CARGO_INCREMENTAL=0`. Il disco della macchina di sviluppo è
  piccolo: niente copie del repo (usare `git worktree`) e pulire ciò che si genera.
- Non provare mai sulla libreria reale dell'utente: usare librerie di prova.
- Piano delle prossime versioni (sottorelease 0.1.6–0.1.14): `docs/plan-0.1.6.md`.
