import { open } from "@tauri-apps/plugin-dialog";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { api, h, media, formatBytes, fmtInt, fmtInputDate, parseInputDate, type Person, type FacesStatus, type Album, type FilterName, type GridItem, type LibraryInfo, type Progress, type ExportOptions, type AlbumSort } from "./api";
import { Grid, MIN_THUMB, MAX_THUMB } from "./grid";
import { icon, type IconName } from "./icons";
import { dialog } from "./dialog";
import { applyTheme, loadTheme, themePicker, THEMES, THEME_LABELS } from "./theme";
import { Viewer } from "./viewer";
// La mappa (MapLibre, ~1 MB) si carica solo quando serve.
import type { PhotoMap } from "./map";

applyTheme(loadTheme());

type MenuEntry = [string, () => void] | "-";
/** Ogni quanto aggiornare la griglia durante un import (ms). */
const IMPORT_REFRESH_MS = 4000;

type View =
  | { kind: "filter"; filter: FilterName }
  | { kind: "album"; id: number }
  | { kind: "map" }
  | { kind: "people" }
  | { kind: "person"; id: number }
  | { kind: "ids"; ids: number[]; title: string }
  | { kind: "search"; query: string };

const FILTERS: { filter: FilterName; label: string; icon: IconName }[] = [
  { filter: "all", label: "Libreria", icon: "library" },
  { filter: "favorites", label: "Preferiti", icon: "heart" },
  { filter: "videos", label: "Video", icon: "video" },
  { filter: "raw", label: "RAW", icon: "raw" },
  { filter: "screenshots", label: "Screenshot", icon: "screenshot" },
];
const OTHER: { filter: FilterName; label: string; icon: IconName }[] = [
  { filter: "hidden", label: "Nascosti", icon: "hidden" },
  { filter: "trash", label: "Eliminati di recente", icon: "trash" },
];

class App {
  private root = document.getElementById("app")!;
  private sidebar = h("nav", { class: "sidebar" });
  private toolbar = h("header", { class: "toolbar", "data-tauri-drag-region": "" });
  private content = h("main", { class: "content" });
  private grid = new Grid();
  private mapP?: Promise<PhotoMap>;
  private viewer = new Viewer();
  private view: View = { kind: "filter", filter: "all" };
  private albums: Album[] = [];
  private info: LibraryInfo | null = null;
  private importing = false;
  private persons: Person[] = [];
  /** Avanzamento dell'analisi dei volti, mostrato in fondo alla barra laterale. */
  private facesLine = "";

  async start() {
    this.root.append(h("div", { class: "shell" }, this.sidebar, h("div", { class: "main" }, this.toolbar, this.content)), this.viewer.el);
    this.grid.onOpen = (i) => this.viewer.open(this.grid.ids(), i);
    this.grid.onSelect = () => this.renderToolbar();
    this.grid.onContext = (e, i) => this.contextMenu(e, i);
    this.grid.onFavorite = (id, v) => this.act(() => api.setFavorite([id], v));
    this.viewer.onClose = (changed) => { if (changed) this.act(async () => {}); this.grid.el.focus(); };
    this.viewer.onShowOnMap = async (lat, lon) => { await this.go({ kind: "map" }); (await this.getMap()).flyTo(lat, lon); };
    this.buildToolbar();
    document.addEventListener("click", () => document.querySelector(".menu")?.remove());
    this.setupDragDrop();

    api.onIntegrityWarning((bad) => {
      dialog.alert("Possibile problema al disco",
        `Il controllo a campione all'avvio ha trovato ${fmtInt(bad)} originali danneggiati o mancanti. Apri Importa → «Verifica integrità della libreria…» per il controllo completo.`);
    });
    api.onFacesProgress((p) => {
      if (p.phase === "scan") this.facesLine = p.total ? `Analisi volti: ${fmtInt(p.done)} / ${fmtInt(p.total)}` : "";
      else if (p.phase === "download") this.facesLine = `Download modelli: ${Math.min(100, Math.round((100 * p.done) / Math.max(1, p.total)))}%`;
      else this.facesLine = "";
      if (p.phase === "error" && p.message) dialog.alert("Riconoscimento volti", p.message);
      this.renderSidebarFooter();
      // Le persone compaiono mentre l'analisi procede.
      if ((p.phase === "done" || p.phase === "scan") && this.view.kind === "people") void this.throttledPeople();
    });
    // Controllo aggiornamenti poco dopo l'avvio, senza disturbare se non c'è rete.
    setTimeout(() => this.checkUpdates(false), 8000);
    this.info = await api.libraryInfo();
    if (!this.info) {
      const offline = await api.offlineLibrary();
      return offline ? this.offline(offline) : this.welcome();
    }
    await this.loadAlbums();
    this.go(this.view);
  }

  /** Nuova versione su GitHub: chiede se installarla (scarica, installa, riavvia). */
  private async checkUpdates(manual: boolean) {
    let up: Awaited<ReturnType<typeof api.checkUpdate>>;
    try {
      up = await api.checkUpdate();
    } catch (e) {
      if (manual) dialog.alert("Impossibile controllare gli aggiornamenti", String(e));
      return;
    }
    if (!up) {
      if (manual) dialog.alert("Nessun aggiornamento", "Stai usando la versione più recente di PhotoApp.");
      return;
    }
    if (!manual && localStorage.getItem("update-skip") === up.version) return;
    const notes = up.notes ? `\n\n${up.notes.slice(0, 600)}` : "";
    const i = await dialog.choose(`PhotoApp ${up.version} è disponibile`,
      `Vuoi installarla ora? L'app si riavvierà al termine. La libreria non viene toccata.${notes}`,
      [{ label: "Salta questa versione" }, { label: "Più tardi" }, { label: "Installa", primary: true }]);
    if (i === 0) localStorage.setItem("update-skip", up.version);
    if (i !== 2) return;
    if (this.importing) {
      dialog.alert("Import in corso", "Installa l'aggiornamento al termine dell'importazione (menu Importa → «Cerca aggiornamenti…»).");
      return;
    }
    const bar = h("div", { class: "bar-fill" });
    const label = h("div", { class: "imp-label" }, `Download di PhotoApp ${up.version}…`);
    const panel = h("div", { class: "import-panel" }, label, h("div", { class: "bar" }, bar));
    document.body.append(panel);
    const un = await api.onUpdateProgress((got, total) => {
      if (total) bar.style.width = `${(100 * got) / total}%`;
    });
    try {
      await api.installUpdate();
    } catch (e) {
      dialog.alert("Aggiornamento non riuscito", String(e));
    } finally {
      un();
      panel.remove();
    }
  }

  /** L'ultima libreria non è raggiungibile: non proporre di crearne una nuova. */
  private offline(path: string) {
    const retry = async () => {
      try {
        this.info = await api.openLibrary(path, false);
        await this.loadAlbums();
        this.go({ kind: "filter", filter: "all" });
      } catch {
        dialog.alert("Libreria ancora non raggiungibile", `Controlla che il disco sia collegato e che la cartella esista:\n${path}`);
      }
    };
    this.sidebar.replaceChildren();
    this.toolbar.replaceChildren();
    this.content.replaceChildren(
      h("div", { class: "welcome" },
        h("img", { src: "/icon.svg", class: "welcome-icon" }),
        h("h1", {}, "Libreria non raggiungibile"),
        h("p", {}, "L'ultima libreria usata si trova in una posizione che ora non è disponibile, probabilmente un disco esterno scollegato. Le tue foto non sono state toccate."),
        h("p", { class: "muted" }, path),
        h("div", { class: "row" },
          h("button", { class: "btn primary", onclick: retry }, "Riprova"),
          h("button", { class: "btn", onclick: () => this.welcome() }, "Usa un'altra libreria…")),
      ),
    );
  }

  // ---------- Schermata iniziale ----------

  /** Primo avvio, oppure `switching`: cambio di libreria da quella aperta. */
  private async welcome(switching = false) {
    const def = await api.defaultLibraryPath();
    const apple = switching ? null : await api.appleLibraryPath();
    const pathInput = h("input", { class: "path-input", value: def, spellcheck: false });
    const create = async (mustExist = false) => {
      try {
        this.info = await api.openLibrary(pathInput.value, !mustExist);
        this.grid.clearSelection();
        await this.loadAlbums();
        this.go({ kind: "filter", filter: "all" });
        if (apple && await dialog.confirm("Importare la libreria di Apple Foto?", "È stata trovata nella cartella Immagini. Verrà solo letta, mai modificata.", "Importa")) this.importApple(apple);
      } catch (e) { dialog.alert("Impossibile aprire la libreria", String(e)); }
    };
    const back = this.view;
    if (!switching) this.sidebar.replaceChildren();
    this.toolbar.replaceChildren();
    this.content.replaceChildren(
      h("div", { class: "welcome" },
        h("img", { src: "/icon.svg", class: "welcome-icon" }),
        h("h1", {}, switching ? "Cambia libreria" : "Benvenuto in PhotoApp"),
        h("p", {}, "La libreria è una cartella che contiene catalogo e originali compressi senza perdita. Può stare anche su un disco esterno."),
        switching ? h("p", { class: "muted" }, `Libreria attuale: ${this.info?.path ?? ""}`) : null,
        switching ? null : h("div", { class: "field" }, "Aspetto", themePicker()),
        h("label", { class: "field" }, "Posizione della libreria", h("div", { class: "row" }, pathInput,
          h("button", { class: "btn", onclick: async () => {
            const dir = await open({ directory: true, title: "Scegli dove creare la libreria" });
            if (typeof dir === "string") pathInput.value = `${dir}/PhotoApp.photoapp`;
          } }, "Scegli…"))),
        h("div", { class: "row" },
          h("button", { class: "btn primary", onclick: () => create() }, "Crea libreria"),
          h("button", { class: "btn", onclick: async () => {
            const dir = await open({ directory: true, title: "Apri una libreria .photoapp" });
            if (typeof dir === "string") { pathInput.value = dir; create(true); }
          } }, "Apri esistente…"),
          switching ? h("button", { class: "btn", onclick: () => { this.renderSidebar(); this.go(back); } }, "Annulla") : null),
      ),
    );
  }

  // ---------- Navigazione ----------

  private getMap(): Promise<PhotoMap> {
    this.mapP ??= import("./map").then(({ PhotoMap }) => {
      const m = new PhotoMap();
      m.onOpenIds = (ids, title) => this.go({ kind: "ids", ids, title });
      return m;
    });
    return this.mapP;
  }

  private async loadAlbums() {
    [this.albums, this.info] = await Promise.all([api.albums(), api.libraryInfo()]);
    this.renderSidebar();
  }

  private sameView(a: View, b: View) {
    return a.kind === b.kind && (a.kind !== "filter" || a.filter === (b as typeof a).filter)
      && (a.kind !== "album" || a.id === (b as typeof a).id) && (a.kind !== "person" || a.id === (b as typeof a).id);
  }

  async go(v: View) {
    if (!this.sameView(v, this.view) || v.kind === "ids") this.grid.clearSelection();
    this.view = v;
    if (v.kind !== "search" && this.searchInput.value) { this.searchInput.value = ""; this.beforeSearch = null; }
    this.renderSidebar();
    if (v.kind === "map") {
      this.renderToolbar();
      const map = await this.getMap();
      if (this.view !== v) return;
      this.content.replaceChildren(map.el);
      await map.show();
      return;
    }
    if (v.kind === "people") {
      this.renderToolbar();
      await this.showPeople();
      return;
    }
    if (this.grid.el.parentElement !== this.content || this.content.childElementCount > 1) this.content.replaceChildren(this.grid.el);
    await this.refresh(false);
    this.grid.el.focus();
  }

  private refreshSeq = 0;
  private async refresh(keepScroll: boolean) {
    const view = this.view;
    if (view.kind === "map") { await (await this.getMap()).show(); return; }
    if (view.kind === "people") { await this.showPeople(); return; }
    // Solo la risposta più recente conta: click rapidi o aggiornamenti durante
    // l'import non devono mostrare la vista sbagliata.
    const seq = ++this.refreshSeq;
    let items: GridItem[];
    if (view.kind === "album") items = await api.grid("all", view.id);
    else if (view.kind === "ids") items = await api.gridIds(view.ids);
    else if (view.kind === "search") items = await api.search(view.query);
    else if (view.kind === "person") items = await api.personGrid(view.id);
    else items = await api.grid(view.filter);
    if (seq !== this.refreshSeq || view !== this.view) return;
    // Il catalogo restituisce già dal più recente al più vecchio: le foto
    // nuove stanno in cima e la vista parte dall'alto.
    // La griglia non va mai staccata dal DOM durante un aggiornamento: WebKit
    // azzera lo scroll di un elemento rimosso e la vista resterebbe vuota.
    if (this.grid.el.parentElement !== this.content) this.content.replaceChildren(this.grid.el);
    this.content.querySelector(":scope > .empty")?.remove();
    // Stesso aspetto ovunque: più recenti in cima, raggruppate per mese.
    // Il cestino fa eccezione perché è ordinato per data di eliminazione.
    // Album in ordine personalizzato: niente intestazioni per mese, riordino col trascinamento.
    const album = view.kind === "album" ? this.albums.find((a) => a.id === view.id) : undefined;
    const manual = album?.sort === "manual";
    this.grid.onReorder = album && manual
      ? (ids, before) => { void this.act(() => api.reorderAlbum(album.id, ids, before), true); }
      : null;
    this.grid.setItems(items, { headers: !this.inTrash && !manual, keepScroll });
    if (!items.length) this.content.append(this.emptyState());
    this.renderToolbar();
  }

  private emptyState() {
    const msg = this.view.kind === "filter" && this.view.filter === "all"
      ? h("div", { class: "empty" }, h("h2", {}, "La libreria è vuota"), h("p", {}, "Importa una cartella, trascinala qui, oppure importa la libreria di Apple Foto."),
          h("div", { class: "row" },
            h("button", { class: "btn primary", onclick: () => this.importFolder() }, "Importa cartella…"),
            h("button", { class: "btn", onclick: () => this.importApple() }, "Importa da Apple Foto…")))
      : this.inTrash
        ? h("div", { class: "empty" }, h("h2", {}, "Il cestino è vuoto"), h("p", {}, "Gli elementi eliminati restano qui 30 giorni, poi vengono cancellati definitivamente."))
        : this.view.kind === "search"
          ? h("div", { class: "empty" }, h("h2", {}, "Nessun risultato"), h("p", {}, "Prova con un nome di file, un titolo, una fotocamera, un album, un anno (2023) o un mese (agosto)."))
          : this.view.kind === "filter" && this.view.filter === "screenshots"
            ? h("div", { class: "empty" }, h("h2", {}, "Nessuno screenshot"), h("p", {}, "Le catture dello schermo vengono riconosciute automaticamente durante l'import."))
            : h("div", { class: "empty" }, h("p", {}, "Nessun elemento"));
    return msg;
  }

  // ---------- Barra laterale ----------

  private navItem(label: string, ic: IconName, active: boolean, onclick: () => void, extra?: HTMLElement) {
    return h("button", { class: `nav-item${active ? " active" : ""}`, onclick }, h("span", { class: "nav-icon" }, icon(ic)), h("span", { class: "nav-label" }, label), extra ?? null);
  }

  private renderSidebar() {
    const v = this.view;
    const lib = h("div", { class: "nav-section" }, h("div", { class: "nav-title" }, "Foto"));
    for (const f of FILTERS) lib.append(this.navItem(f.label, f.icon, this.sameView(v, { kind: "filter", filter: f.filter }), () => this.go({ kind: "filter", filter: f.filter })));
    lib.append(this.navItem("Persone", "people", v.kind === "people" || v.kind === "person", () => this.go({ kind: "people" })));
    lib.append(this.navItem("Mappa", "globe", v.kind === "map", () => this.go({ kind: "map" })));
    const other = h("div", { class: "nav-section" }, h("div", { class: "nav-title" }, "Altro"));
    for (const f of OTHER) other.append(this.navItem(f.label, f.icon, this.sameView(v, { kind: "filter", filter: f.filter }), () => this.go({ kind: "filter", filter: f.filter })));

    const albums = h("div", { class: "nav-section" },
      h("div", { class: "nav-title" }, "Album", h("button", { class: "nav-add", title: "Nuovo album o cartella", onclick: (e: MouseEvent) => {
        e.stopPropagation();
        this.menu(e, [["Nuovo album…", () => this.newAlbum()], ["Nuova cartella…", () => this.newAlbum(null, true)]]);
      } }, icon("plus", 15))));
    const children = new Map<number | null, Album[]>();
    const ids = new Set(this.albums.map((a) => a.id));
    for (const a of this.albums) {
      // Un album il cui genitore non esiste più va al primo livello.
      const k = a.parent_id !== null && ids.has(a.parent_id) ? a.parent_id : null;
      if (!children.has(k)) children.set(k, []);
      children.get(k)!.push(a);
    }
    const addLevel = (parent: number | null, depth: number) => {
      const list = children.get(parent) ?? [];
      for (const a of list) {
        const item = this.navItem(a.name, a.is_folder ? "folder" : "album", v.kind === "album" && v.id === a.id,
          () => (a.is_folder ? null : this.go({ kind: "album", id: a.id })),
          a.is_folder ? undefined : h("span", { class: "nav-count" }, String(a.count)));
        item.style.paddingLeft = `${10 + depth * 14}px`;
        item.addEventListener("contextmenu", (e) => { e.preventDefault(); this.albumMenu(e, a); });
        // Album e cartelle si trascinano dentro una cartella.
        item.draggable = true;
        item.addEventListener("dragstart", (e) => { e.dataTransfer?.setData("application/x-album", String(a.id)); });
        // Drop di foto sull'album, o di un album sulla cartella.
        const isAlbumDrag = (e: DragEvent) => e.dataTransfer?.types.includes("application/x-album") ?? false;
        item.addEventListener("dragover", (e) => {
          if (isAlbumDrag(e) ? a.is_folder : !a.is_folder) { e.preventDefault(); item.classList.add("drop"); }
        });
        item.addEventListener("dragleave", () => item.classList.remove("drop"));
        item.addEventListener("drop", async (e) => {
          e.preventDefault(); item.classList.remove("drop");
          const moved = e.dataTransfer?.getData("application/x-album");
          if (moved) {
            if (+moved !== a.id) await this.act(() => api.moveAlbum(+moved, a.id), true);
            return;
          }
          const sel = this.grid.selectedIds();
          if (sel.length) await this.act(() => api.addToAlbum(a.id, sel), true);
        });
        albums.append(item);
        addLevel(a.id, depth + 1);
      }
    };
    addLevel(null, 0);

    this.sidebar.replaceChildren(h("div", { class: "sidebar-drag", "data-tauri-drag-region": "" }), h("div", { class: "nav-scroll" }, lib, albums, other), h("div", { class: "sidebar-footer" }));
    this.renderSidebarFooter();
  }

  private renderSidebarFooter() {
    const f = this.sidebar.querySelector(".sidebar-footer");
    if (!f || !this.info) return;
    const s = this.info.stats;
    const saved = s.orig_bytes - s.stored_bytes;
    f.replaceChildren(
      h("div", {}, `${fmtInt(s.assets)} elementi · ${formatBytes(s.stored_bytes)}`),
      saved > 0 ? h("div", { class: "muted" }, `Risparmiati ${formatBytes(saved)} (${Math.round((100 * saved) / s.orig_bytes)}%)`) : "",
      this.facesLine ? h("div", { class: "muted" }, this.facesLine) : "",
      h("div", { class: "row footer-links" },
        h("button", { class: "link", title: this.info.path, onclick: () => this.switchLibrary() }, "Cambia libreria…"),
        h("button", { class: "link", onclick: (e: MouseEvent) => { e.stopPropagation(); this.themeMenu(e); } }, `Aspetto: ${THEME_LABELS[loadTheme()]}`)),
    );
  }

  private switchLibrary() {
    this.welcome(true);
  }


  // ---------- Toolbar ----------

  private viewTitle(): string {
    const v = this.view;
    if (v.kind === "map") return "Mappa";
    if (v.kind === "ids") return v.title;
    if (v.kind === "search") return "Ricerca";
    if (v.kind === "album") return this.albums.find((a) => a.id === v.id)?.name ?? "Album";
    if (v.kind === "people") return "Persone";
    if (v.kind === "person") return this.persons.find((p) => p.id === v.id)?.name ?? "Senza nome";
    return [...FILTERS, ...OTHER].find((f) => f.filter === v.filter)?.label ?? "Foto";
  }

  /**
   * Esegue un'azione sulla libreria: segnala gli errori, aggiorna la vista e
   * (se `albums`) la barra laterale. Le statistiche si rileggono comunque.
   */
  private async act(fn: () => Promise<unknown>, albums = false) {
    try { await fn(); } catch (e) { dialog.alert("Operazione non riuscita", String(e)); }
    if (albums) await this.loadAlbums();
    else api.libraryInfo().then((i) => { this.info = i; this.renderSidebarFooter(); }).catch(() => {});
    await this.refresh(true);
  }

  private sel() { return this.grid.selectedIds(); }
  private favorite(v: boolean) { const s = this.sel(); return this.act(() => api.setFavorite(s, v)); }
  private hide(v: boolean) { const s = this.sel(); return this.act(() => api.setHidden(s, v)); }
  private trashSel(restore: boolean) { const s = this.sel(); return this.act(() => api.trash(s, restore)); }

  /** Eliminazione definitiva della selezione (dal cestino) o di tutto il cestino. */
  private async purge(all: boolean) {
    const ids = this.sel();
    const n = all ? this.grid.length : ids.length;
    if (!n) return;
    const ok = await dialog.confirm(
      all ? "Svuotare il cestino?" : `Eliminare definitivamente ${fmtInt(n)} ${n === 1 ? "elemento" : "elementi"}?`,
      "Gli originali vengono cancellati dalla libreria e non si possono recuperare. Gli album che li contenevano restano.",
      "Elimina definitivamente", true);
    if (!ok) return;
    let res: [number, number] = [0, 0];
    await this.act(async () => { res = all ? await api.emptyTrash() : await api.purge(ids); });
    if (res[0]) dialog.alert("Eliminazione completata", `${fmtInt(res[0])} elementi eliminati, ${formatBytes(res[1])} liberati sul disco.`);
  }
  private get inTrash() { return this.view.kind === "filter" && this.view.filter === "trash"; }

  // Elementi della barra creati una volta sola: cambiare selezione aggiorna
  // solo testi e pulsanti, senza ricostruire tutto (e senza interrompere il
  // trascinamento del cursore dello zoom).
  private tbTitle = h("h2", { "data-tauri-drag-region": "" });
  private tbCount = h("span", { class: "muted" });
  private tbActions = h("div", { class: "tb-actions" });
  private tbKey = "";
  private searchInput = h("input", { type: "search", class: "search-input", placeholder: "Cerca", spellcheck: false });
  private searchTimer = 0;
  /** Vista da cui si è partiti a cercare: ci si torna svuotando il campo. */
  private beforeSearch: View | null = null;
  private zoomInput = h("input", { type: "range", min: String(MIN_THUMB), max: String(MAX_THUMB), class: "zoom", title: "Dimensione miniature" });

  private buildToolbar() {
    this.zoomInput.addEventListener("input", () => this.grid.setSize(parseFloat(this.zoomInput.value)));
    this.searchInput.addEventListener("input", () => {
      clearTimeout(this.searchTimer);
      this.searchTimer = window.setTimeout(() => this.search(this.searchInput.value), 220);
    });
    this.searchInput.addEventListener("keydown", (e) => {
      if (e.key === "Escape") { this.searchInput.value = ""; this.search(""); this.grid.el.focus(); }
      else if (e.key === "Enter") { clearTimeout(this.searchTimer); this.search(this.searchInput.value); }
    });
    this.toolbar.replaceChildren(
      h("div", { class: "tb-title", "data-tauri-drag-region": "" }, this.tbTitle, this.tbCount),
      h("label", { class: "search" }, icon("search", 15), this.searchInput),
      this.zoomInput,
      this.tbActions,
    );
    // Cmd/Ctrl+F porta alla ricerca.
    document.addEventListener("keydown", (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "f" && !this.viewer.isOpen) {
        e.preventDefault(); this.searchInput.focus(); this.searchInput.select();
      }
    });
  }

  private search(q: string) {
    const query = q.trim();
    if (!query) {
      if (this.view.kind === "search") this.go(this.beforeSearch ?? { kind: "filter", filter: "all" });
      this.beforeSearch = null;
      return;
    }
    if (this.view.kind !== "search") this.beforeSearch = this.view;
    this.go({ kind: "search", query });
  }

  private renderToolbar() {
    if (!this.toolbar.contains(this.tbTitle)) this.buildToolbar();
    const n = this.grid.selectedIds().length;
    const isMap = this.view.kind === "map" || this.view.kind === "people";
    this.tbTitle.textContent = this.viewTitle();
    this.tbCount.textContent = this.view.kind === "people" ? (this.persons.length ? `${fmtInt(this.persons.length)} persone` : "") : isMap ? "" : n ? `${fmtInt(n)} selezionati` : `${fmtInt(this.grid.length)} elementi`;
    this.zoomInput.hidden = isMap;
    if (document.activeElement !== this.zoomInput) this.zoomInput.value = String(this.grid.targetSize);
    const person = this.view.kind === "person" ? this.view.id : null;
    const key = `${isMap}|${n > 0}|${this.inTrash}|${this.importing}|${this.grid.length > 0}|${person}`;
    if (key === this.tbKey) return;
    this.tbKey = key;
    this.tbActions.replaceChildren();
    if (n && !isMap) {
      this.tbActions.append(
        h("button", { class: "btn", onclick: (e: MouseEvent) => { e.stopPropagation(); this.albumPicker(e, this.sel()); } }, "Aggiungi ad album"),
        h("button", { class: "icon-btn", title: "Aggiungi ai preferiti", onclick: () => this.favorite(true) }, icon("heart")),
        ...(this.inTrash
          ? [h("button", { class: "btn", onclick: () => this.trashSel(true) }, "Ripristina"),
             h("button", { class: "btn danger", onclick: () => this.purge(false) }, "Elimina definitivamente")]
          : [h("button", { class: "icon-btn", title: "Elimina", onclick: () => this.trashSel(false) }, icon("trash"))]),
      );
    } else if (this.inTrash && this.grid.length) {
      this.tbActions.append(h("button", { class: "btn danger", onclick: () => this.purge(true) }, "Svuota cestino"));
    }
    if (person !== null && !n) {
      this.tbActions.append(h("button", { class: "btn", onclick: (e: MouseEvent) => {
        e.stopPropagation();
        const p = this.persons.find((x) => x.id === person);
        if (p) this.personMenu(e, p);
      } }, "Persona…"));
    }
    this.tbActions.append(
      h("button", { class: "btn primary", disabled: this.importing, onclick: (e: MouseEvent) => { e.stopPropagation(); this.importMenu(e); } }, icon("import", 16), this.importing ? "Importazione…" : "Importa"),
    );
  }

  // ---------- Menu ----------

  private menu(e: MouseEvent, entries: MenuEntry[]) {
    document.querySelector(".menu")?.remove();
    const m = h("div", { class: "menu" });
    for (const en of entries) {
      if (en === "-") { m.append(h("div", { class: "menu-sep" })); continue; }
      m.append(h("button", { class: "menu-item", onclick: () => { m.remove(); en[1](); } }, en[0]));
    }
    document.body.append(m);
    const r = m.getBoundingClientRect();
    m.style.left = `${Math.min(e.clientX, innerWidth - r.width - 8)}px`;
    m.style.top = `${Math.min(e.clientY, innerHeight - r.height - 8)}px`;
  }

  private themeMenu(e: MouseEvent) {
    this.menu(e, THEMES.map((t): MenuEntry =>
      [`${loadTheme() === t ? "✓ " : "   "}${THEME_LABELS[t]}`, () => { applyTheme(t); this.renderSidebarFooter(); }]));
  }

  private async importMenu(e: MouseEvent) {
    const def = await api.appleLibraryPath();
    const entries: MenuEntry[] = [["Cartella o disco…", () => this.importFolder()], "-"];
    if (def) entries.push([`Apple Foto: ${def.split(/[\\/]/).pop()}`, () => this.importApple(def)]);
    entries.push([def ? "Altra libreria di Apple Foto…" : "Libreria di Apple Foto…", () => this.importApple(undefined, true)]);
    entries.push("-", ["Verifica integrità della libreria…", () => this.verify()], ["Backup del catalogo…", () => this.backupsDialog()], ["Cerca aggiornamenti…", () => this.checkUpdates(true)]);
    this.menu(e, entries);
  }

  /**
   * Data e ora: per un solo elemento si sceglie il valore, per più elementi
   * si spostano tutti della stessa quantità (es. fotocamera con l'ora sbagliata).
   */
  private async editDate(ids: number[]) {
    if (!ids.length) return;
    if (ids.length === 1) {
      const a = await api.asset(ids[0]);
      const v = await dialog.prompt("Data e ora dello scatto", fmtInputDate(a.taken_at), { message: "Formato: AAAA-MM-GG HH:MM (ora locale dello scatto).", ok: "Salva" });
      if (v === null) return;
      const t = parseInputDate(v);
      if (t === null) return dialog.alert("Data non valida", "Usa il formato AAAA-MM-GG HH:MM, ad esempio 2023-08-14 18:30.");
      return this.act(() => api.setTakenAt(ids, t));
    }
    const v = await dialog.prompt(`Sposta la data di ${fmtInt(ids.length)} elementi`, "+1h", {
      message: "Di quanto spostarle, in avanti (+) o indietro (−): ad esempio +1h, -30m, +2g, -1g 3h.", ok: "Sposta" });
    if (v === null) return;
    // Un segno all'inizio vale per tutto: "-1g 3h" = indietro di 27 ore.
    const text = v.replace(/−/g, "-").trim();
    const back = text.startsWith("-");
    let shift = 0;
    for (const [, n, unit] of text.matchAll(/(\d+)\s*(g|d|h|m|s)/gi)) {
      shift += +n * { g: 86400, d: 86400, h: 3600, m: 60, s: 1 }[unit.toLowerCase() as "g"];
    }
    if (!shift) return dialog.alert("Spostamento non valido", "Esempi: +1h, -30m, +2g.");
    if (back) shift = -shift;
    return this.act(() => api.setTakenAt(ids, null, shift));
  }

  /** Backup del catalogo: elenco, backup immediato, ripristino. */
  private async backupsDialog() {
    const list = await api.backups().catch(() => []);
    const back = h("div", { class: "dlg-back" });
    const close = () => back.remove();
    const label = (n: string) => {
      const m = n.match(/^library-(\d{4})(\d{2})(\d{2})-(\d{2})(\d{2})\d{2}-(.+)\.db$/);
      if (!m) return n;
      const kind: Record<string, string> = { giornaliero: "automatico", manuale: "manuale", "prima-del-ripristino": "prima di un ripristino", danneggiato: "catalogo danneggiato" };
      const why = kind[m[6]] ?? (m[6].startsWith("prima-della-v") ? `prima dell'aggiornamento alla ${m[6].slice(10)}` : m[6]);
      return `${m[3]}/${m[2]}/${m[1]} ${m[4]}:${m[5]} — ${why}`;
    };
    const rows = list.length
      ? list.map((b) => h("div", { class: "backup-row" },
          h("span", {}, label(b.name)), h("span", { class: "muted" }, formatBytes(b.size)),
          h("button", { class: "btn", onclick: async () => {
            if (!(await dialog.confirm("Ripristinare questo backup?", `Album, preferiti, modifiche e metadati torneranno come erano al momento del backup (${label(b.name)}). Il catalogo attuale viene conservato tra i backup. Le foto importate dopo resteranno su disco ma non nel catalogo: reimportale per ritrovarle.`, "Ripristina", true))) return;
            close();
            try {
              this.info = await api.restoreBackup(b.name);
              await this.loadAlbums();
              this.go({ kind: "filter", filter: "all" });
              dialog.alert("Backup ripristinato", "Il catalogo è tornato allo stato del backup.");
            } catch (e) { dialog.alert("Ripristino non riuscito", String(e)); }
          } }, "Ripristina")))
      : [h("p", { class: "muted" }, "Ancora nessun backup. Ne viene fatto uno al giorno in automatico.")];
    back.append(h("div", { class: "dlg wide", role: "dialog" },
      h("h3", {}, "Backup del catalogo"),
      h("p", { class: "dlg-msg" }, "Il catalogo contiene album, preferiti, modifiche e metadati. PhotoApp ne salva una copia al giorno (le ultime 7) e prima di ogni aggiornamento, nella cartella «backups» della libreria. Gli originali delle foto non sono inclusi: per quelli serve un backup del disco."),
      h("div", { class: "backup-list" }, ...rows),
      h("div", { class: "dlg-buttons" },
        h("button", { class: "btn", onclick: async () => {
          try { await api.backupNow(); close(); this.backupsDialog(); } catch (e) { dialog.alert("Backup non riuscito", String(e)); }
        } }, "Crea un backup ora"),
        h("button", { class: "btn primary", onclick: close }, "Chiudi"))));
    back.addEventListener("mousedown", (e) => { if (e.target === back) close(); });
    document.body.append(back);
  }

  /** Ricontrolla che ogni originale sia ancora identico a quello importato. */
  private async verify() {
    if (this.importing) return;
    const wait = h("div", { class: "import-panel" }, h("div", { class: "imp-label" }, "Verifica degli originali in corso…"));
    document.body.append(wait);
    try {
      const [bad, [orphans, orphanBytes]] = await Promise.all([api.verify(), api.orphans()]);
      wait.remove();
      await dialog.alert(bad.length ? "Attenzione: originali danneggiati" : "Libreria integra",
        bad.length
          ? `${bad.length} originali mancano o non corrispondono più a quelli importati (disco danneggiato o file rimossi):\n${bad.slice(0, 10).join("\n")}${bad.length > 10 ? `\n… e altri ${bad.length - 10}` : ""}\n\nConserva i file di partenza o un backup del disco: sono l'unica copia integra di queste foto.`
          : "Tutti gli originali sono identici bit per bit a quelli importati.");
      if (orphans) await this.handleOrphans(orphans, orphanBytes);
    } catch (e) {
      dialog.alert("Verifica non riuscita", String(e));
    } finally {
      wait.remove();
    }
  }

  /** Originali presenti su disco ma non nel catalogo: recuperarli o eliminarli. */
  private async handleOrphans(n: number, bytes: number) {
    const choice = await dialog.choose(
      `${fmtInt(n)} originali non sono nel catalogo`,
      `Nella libreria ci sono ${fmtInt(n)} file (${formatBytes(bytes)}) che il catalogo non elenca più: succede dopo il ripristino di un backup o un import interrotto. Puoi riportarli nella libreria (date e posizioni vengono rilette dai file; album e preferiti no) oppure eliminarli per liberare spazio.`,
      [{ label: "Elimina", danger: true }, { label: "Lascia così" }, { label: "Recupera nella libreria", primary: true }]);
    if (choice === 2) {
      const res = await this.runImport(() => api.recoverOrphans());
      if (res) dialog.alert("Recupero completato", `${fmtInt(res.imported)} elementi riportati nella libreria.`);
    } else if (choice === 0) {
      if (!(await dialog.confirm(`Eliminare ${fmtInt(n)} file?`, "Sono originali che non compaiono nella libreria: una volta eliminati non si possono recuperare.", "Elimina", true))) return;
      try {
        const [k, b] = await api.deleteOrphans();
        dialog.alert("Pulizia completata", `${fmtInt(k)} file eliminati, ${formatBytes(b)} liberati.`);
        await this.act(async () => {});
      } catch (e) { dialog.alert("Pulizia non riuscita", String(e)); }
    }
  }

  /** Fa scegliere una libreria .photoslibrary ovunque (anche su un disco esterno). */
  private async pickAppleLibrary(): Promise<string | null> {
    const mac = navigator.userAgent.includes("Mac");
    // Su macOS la libreria è un "pacchetto": si sceglie come un file.
    const sel = mac
      ? await open({ title: "Scegli la libreria di Apple Foto", filters: [{ name: "Libreria Foto", extensions: ["photoslibrary"] }] })
      : await open({ directory: true, title: "Scegli la libreria di Apple Foto (.photoslibrary)" });
    return typeof sel === "string" ? sel : null;
  }

  private albumPicker(e: MouseEvent, ids: number[]) {
    const entries: MenuEntry[] = this.albums.filter((a) => !a.is_folder).map((a): MenuEntry => [a.name, () => this.act(() => api.addToAlbum(a.id, ids), true)]);
    if (entries.length) entries.push("-");
    entries.push(["Nuovo album…", async () => { const id = await this.newAlbum(); if (id) await this.act(() => api.addToAlbum(id, ids), true); }]);
    this.menu(e, entries);
  }

  private contextMenu(e: MouseEvent, index: number) {
    const sel = this.sel();
    const v = this.view;
    const entries: MenuEntry[] = [
      // Apre l'elemento cliccato, non il primo della selezione.
      ["Apri", () => this.viewer.open(this.grid.ids(), index)],
      ["Aggiungi ad album…", () => this.albumPicker(e, sel)],
    ];
    if (v.kind === "album") {
      const clicked = this.grid.ids()[index];
      entries.push(["Rimuovi dall'album", () => this.act(() => api.removeFromAlbum(v.id, sel), true)]);
      entries.push(["Usa come copertina", () => this.act(() => api.setAlbumCover(v.id, clicked), true)]);
      entries.push(["Sposta all'inizio dell'album", () => this.act(() => api.reorderAlbum(v.id, sel, this.grid.ids().find((x) => !sel.includes(x)) ?? null), true)]);
      entries.push(["Sposta alla fine dell'album", () => this.act(() => api.reorderAlbum(v.id, sel, null), true)]);
    }
    if (v.kind === "person") {
      const who = this.persons.find((p) => p.id === v.id)?.name;
      entries.push([who ? `Non è ${who}` : "Non è questa persona", () => this.act(() => this.removeFromPerson(v.id, sel))]);
    }
    entries.push(
      "-",
      v.kind === "filter" && v.filter === "hidden" ? ["Mostra", () => this.hide(false)] : ["Nascondi", () => this.hide(true)],
      ["Modifica data e ora…", () => this.editDate(sel)],
      v.kind === "filter" && v.filter === "screenshots"
        ? ["Non è uno screenshot", () => this.act(() => api.setScreenshot(sel, false))]
        : ["Segna come screenshot", () => this.act(() => api.setScreenshot(sel, true))],
      ["Esporta…", () => this.exportSel(sel)],
      "-",
      ...(this.inTrash
        ? [["Ripristina", () => this.trashSel(true)], ["Elimina definitivamente…", () => this.purge(false)]] as MenuEntry[]
        : [["Elimina", () => this.trashSel(false)]] as MenuEntry[]),
    );
    this.menu(e, entries);
  }

  private albumMenu(e: MouseEvent, a: Album) {
    // Cartelle in cui si può spostare: non se stessa né le sue sottocartelle.
    const inside = new Set<number>([a.id]);
    let grew = true;
    while (grew) {
      grew = false;
      for (const x of this.albums) if (x.parent_id !== null && inside.has(x.parent_id) && !inside.has(x.id)) { inside.add(x.id); grew = true; }
    }
    const targets = this.albums.filter((x) => x.is_folder && !inside.has(x.id) && x.id !== a.parent_id);
    const kind = a.is_folder ? "cartella" : "album";
    const entries: MenuEntry[] = [];
    if (a.is_folder) entries.push(["Nuovo album qui…", () => this.newAlbum(a.id)], ["Nuova cartella qui…", () => this.newAlbum(a.id, true)], "-");
    if (!a.is_folder) {
      const sorts: [AlbumSort, string][] = [["newest", "Più recenti prima"], ["oldest", "Più vecchie prima"], ["manual", "Ordine personalizzato"]];
      for (const [k, label] of sorts) {
        entries.push([`${a.sort === k ? "✓ " : ""}${label}`, () => this.act(() => api.setAlbumSort(a.id, k), true)]);
      }
      entries.push("-");
    }
    entries.push(["Rinomina…", async () => {
      const n = (await dialog.prompt(`Rinomina ${kind}`, a.name, { ok: "Rinomina" }))?.trim();
      if (n) await this.act(() => api.renameAlbum(a.id, n), true);
    }]);
    if (a.parent_id !== null) entries.push(["Sposta al primo livello", () => this.act(() => api.moveAlbum(a.id, null), true)]);
    for (const t of targets) entries.push([`Sposta in «${t.name}»`, () => this.act(() => api.moveAlbum(a.id, t.id), true)]);
    entries.push("-", [`Elimina ${kind}`, async () => {
      const msg = a.is_folder
        ? "Gli album e le cartelle che contiene restano: salgono di un livello. Le foto non vengono toccate."
        : "Le foto restano nella libreria: si elimina solo l'album.";
      if (!(await dialog.confirm(`Eliminare ${a.is_folder ? "la cartella" : "l'album"} «${a.name}»?`, msg, "Elimina", true))) return;
      if (this.view.kind === "album" && this.view.id === a.id) this.view = { kind: "filter", filter: "all" };
      await this.act(() => api.deleteAlbum(a.id), true);
    }]);
    this.menu(e, entries);
  }

  // ---------- Persone ----------

  private peopleTimer = 0;
  private throttledPeople() {
    if (this.peopleTimer) return;
    this.peopleTimer = window.setTimeout(() => { this.peopleTimer = 0; if (this.view.kind === "people") void this.showPeople(); }, 3000);
  }

  /** Elenco delle persone, oppure la spiegazione per attivare il riconoscimento. */
  private async showPeople() {
    const view = this.view;
    const [status, persons] = await Promise.all([api.facesStatus(), api.persons().catch(() => [] as Person[])]);
    if (this.view !== view) return;
    this.persons = persons;
    this.renderToolbar();
    if (!status.enabled) {
      this.content.replaceChildren(this.facesIntro(status));
      return;
    }
    const scroll = this.content.querySelector(".people")?.scrollTop ?? 0;
    const tiles = persons.map((p) => {
      const tile = h("button", { class: "person", onclick: () => this.go({ kind: "person", id: p.id }) },
        h("img", { src: media.face(p.face), alt: "", loading: "lazy" }),
        h("span", { class: `person-name${p.name ? "" : " muted"}` }, p.name ?? "Senza nome"),
        h("span", { class: "muted person-count" }, `${fmtInt(p.count)} foto`));
      tile.addEventListener("contextmenu", (e) => { e.preventDefault(); this.personMenu(e, p); });
      return tile;
    });
    const progress = status.total && status.done < status.total
      ? h("p", { class: "muted" }, `Analisi in corso: ${fmtInt(status.done)} foto su ${fmtInt(status.total)}. Le persone compaiono man mano.`)
      : null;
    const empty = !persons.length
      ? h("div", { class: "empty" }, h("h2", {}, status.running || (status.total && status.done < status.total) ? "Ricerca dei volti in corso…" : "Nessuna persona trovata"),
          h("p", {}, "Una persona compare qui quando il suo volto è in almeno 3 foto."))
      : null;
    const people = h("div", { class: "people" },
      h("div", { class: "people-head" }, progress ?? h("span", {}),
        h("button", { class: "link", onclick: async () => {
          if (!(await dialog.confirm("Disattivare il riconoscimento dei volti?", "L'analisi delle nuove foto si ferma. Le persone già trovate e i nomi restano.", "Disattiva"))) return;
          await api.facesEnable(false).catch((e) => dialog.alert("Operazione non riuscita", String(e)));
          this.showPeople();
        } }, "Disattiva riconoscimento")),
      empty ?? h("div", { class: "people-grid" }, ...tiles));
    this.content.replaceChildren(people);
    people.scrollTop = scroll;
  }

  private facesIntro(status: FacesStatus) {
    const btn = h("button", { class: "btn primary" }, "Attiva riconoscimento volti");
    const note = h("p", { class: "muted" });
    btn.addEventListener("click", async () => {
      btn.disabled = true;
      btn.textContent = status.ready ? "Attivazione…" : "Download dei modelli…";
      try {
        await api.facesEnable(true);
        this.showPeople();
      } catch (e) {
        btn.disabled = false;
        btn.textContent = "Riprova";
        note.textContent = String(e);
      }
    });
    return h("div", { class: "empty" },
      h("h2", {}, "Riconoscimento dei volti"),
      h("p", {}, "PhotoApp può raggruppare le foto per persona, come Apple Foto. Tutto avviene su questo computer: nessuna foto lascia il disco."),
      h("p", { class: "muted" }, status.ready
        ? "L'analisi gira in background usando metà del processore; puoi continuare a usare l'app."
        : `Serve scaricare una volta i modelli (circa ${status.models_mb} MB, OpenCV Zoo). Poi l'analisi gira in background usando metà del processore.`),
      h("div", { class: "row" }, btn), note);
  }

  private personMenu(e: MouseEvent, p: Person) {
    const others = this.persons.filter((x) => x.id !== p.id && x.name);
    const entries: MenuEntry[] = [
      [p.name ? "Rinomina…" : "Dai un nome…", async () => {
        const n = await dialog.prompt(p.name ? "Rinomina" : "Chi è?", p.name ?? "", { placeholder: "Nome", ok: "Salva",
          message: "Se un'altra persona ha già questo nome, le due vengono unite." });
        if (n === null) return;
        try {
          const id = await api.namePerson(p.id, n.trim() || null);
          if (this.view.kind === "person" && id !== p.id) this.view = { kind: "person", id };
        } catch (err) { dialog.alert("Operazione non riuscita", String(err)); }
        this.persons = await api.persons().catch(() => this.persons);
        this.go(this.view);
      }],
    ];
    if (others.length) {
      entries.push("-");
      for (const o of others.slice(0, 15)) entries.push([`Unisci a «${o.name}»`, () => this.act(async () => {
        await api.mergePersons(p.id, o.id);
        this.persons = await api.persons();
        if (this.view.kind === "person") this.view = { kind: "person", id: o.id };
      })]);
    }
    entries.push("-", ["Nascondi questa persona", () => this.act(async () => {
      await api.hidePerson(p.id, true);
      this.persons = await api.persons();
      if (this.view.kind === "person") this.view = { kind: "people" };
    })]);
    this.menu(e, entries);
  }

  /** Toglie la persona dalle foto scelte ("non è lei/lui"). */
  private async removeFromPerson(person: number, ids: number[]) {
    for (const id of ids) {
      for (const f of await api.assetFaces(id)) if (f.person_id === person) await api.setFacePerson(f.id, null);
    }
    this.persons = await api.persons();
  }

  private async newAlbum(parent: number | null = null, folder = false): Promise<number | null> {
    const name = (await dialog.prompt(folder ? "Nuova cartella" : "Nuovo album", "", { placeholder: folder ? "Nome della cartella" : "Nome dell'album", ok: "Crea" }))?.trim();
    if (!name) return null;
    try {
      const id = await api.createAlbum(name, parent, folder);
      await this.loadAlbums();
      return id;
    } catch (e) {
      dialog.alert("Impossibile creare l'album", String(e));
      return null;
    }
  }

  private exportOpts: ExportOptions = (() => {
    const def: ExportOptions = { format: "original", apply_edits: false, quality: 92, max_side: null, folders: "flat", xmp: false, set_mtime: true, live_video: true };
    try { return { ...def, ...JSON.parse(localStorage.getItem("export-options") ?? "{}") }; } catch { return def; }
  })();

  /** Finestra con le opzioni di export, poi scelta della cartella e avanzamento. */
  private async exportSel(ids: number[]) {
    if (!ids.length) return;
    const o = { ...this.exportOpts };
    const sel = <T extends string>(value: T, options: [T, string][], on: (v: T) => void) => {
      const s = h("select", { class: "dlg-input" }, ...options.map(([v, l]) => h("option", { value: v, selected: v === value }, l)));
      s.addEventListener("change", () => { on(s.value as T); update(); });
      return s;
    };
    const check = (label: string, value: boolean, on: (v: boolean) => void) => {
      const c = h("input", { type: "checkbox", checked: value });
      c.addEventListener("change", () => { on(c.checked); update(); });
      return h("label", { class: "check" }, c, label);
    };
    const quality = h("input", { type: "range", min: "50", max: "100", value: String(o.quality) });
    const qVal = h("span", { class: "muted" }, String(o.quality));
    quality.addEventListener("input", () => { o.quality = +quality.value; qVal.textContent = quality.value; });
    const editsRow = check("Applica le modifiche (le foto modificate escono in JPEG)", o.apply_edits, (v) => (o.apply_edits = v));
    const qualityRow = h("label", { class: "field" }, "Qualità JPEG", h("div", { class: "row" }, quality, qVal));
    const sizeRow = h("label", { class: "field" }, "Dimensioni",
      sel(String(o.max_side ?? 0), [["0", "Originali"], ["4096", "Lato lungo 4096 px"], ["2048", "Lato lungo 2048 px"], ["1080", "Lato lungo 1080 px"]], (v) => (o.max_side = +v || null)));
    const update = () => {
      editsRow.hidden = o.format !== "original";
      qualityRow.hidden = o.format !== "jpeg";
      sizeRow.hidden = o.format === "original";
    };
    const ok = await new Promise<boolean>((resolve) => {
      const done = (v: boolean) => { back.remove(); resolve(v); };
      const back = h("div", { class: "dlg-back" }, h("div", { class: "dlg", role: "dialog" },
        h("h3", {}, `Esporta ${fmtInt(ids.length)} ${ids.length === 1 ? "elemento" : "elementi"}`),
        h("label", { class: "field" }, "Formato", sel(o.format, [["original", "Originali (identici bit per bit)"], ["jpeg", "JPEG"], ["png", "PNG"]], (v) => (o.format = v))),
        editsRow, qualityRow, sizeRow,
        h("label", { class: "field" }, "Sottocartelle", sel(o.folders, [["flat", "Nessuna"], ["date", "Per anno e mese"], ["album", "Per album"]], (v) => (o.folders = v))),
        check("File XMP con titolo, didascalia, posizione, preferito e album", o.xmp, (v) => (o.xmp = v)),
        check("Data dei file uguale alla data di scatto", o.set_mtime, (v) => (o.set_mtime = v)),
        check("Includi il video delle Live Photo", o.live_video, (v) => (o.live_video = v)),
        h("div", { class: "dlg-buttons" },
          h("button", { class: "btn", onclick: () => done(false) }, "Annulla"),
          h("button", { class: "btn primary", onclick: () => done(true) }, "Esporta…"))));
      back.addEventListener("keydown", (e) => { if (e.key === "Escape") done(false); });
      document.body.append(back);
      update();
    });
    if (!ok) return;
    this.exportOpts = o;
    localStorage.setItem("export-options", JSON.stringify(o));
    const dir = await open({ directory: true, title: "Esporta in…" });
    if (typeof dir !== "string") return;

    const bar = h("div", { class: "bar-fill" });
    const label = h("div", { class: "imp-label" }, "Esportazione…");
    const panel = h("div", { class: "import-panel" }, label, h("div", { class: "bar" }, bar),
      h("button", { class: "btn", onclick: () => api.cancelExport() }, "Interrompi"));
    document.body.append(panel);
    const un = await api.onExportProgress((p) => {
      bar.style.width = `${p.total ? (100 * p.done) / p.total : 0}%`;
      label.textContent = `Esportazione ${fmtInt(p.done)} / ${fmtInt(p.total)}`;
    });
    try {
      const r = await api.export(ids, dir, o);
      const ok = r.done - r.errors.length;
      const head = r.cancelled ? `Interrotta: ${fmtInt(ok)} elementi esportati.` : `${fmtInt(ok)} elementi esportati.`;
      if (r.errors.length) {
        const more = r.errors.length > 10 ? `\n… e altri ${r.errors.length - 10}` : "";
        dialog.alert("Esportazione completata con errori", `${head}\n\n${r.errors.length} non esportati:\n${r.errors.slice(0, 10).join("\n")}${more}`);
      } else {
        dialog.alert(r.cancelled ? "Esportazione interrotta" : "Esportazione completata", head);
      }
    } catch (e) {
      dialog.alert("Esportazione non riuscita", String(e));
    } finally {
      un();
      panel.remove();
    }
  }

  // ---------- Import ----------

  private setupDragDrop() {
    getCurrentWebview().onDragDropEvent(async (ev) => {
      if (ev.payload.type !== "drop" || !this.info) return;
      for (const p of ev.payload.paths) {
        if (p.endsWith(".photoslibrary")) await this.importApple(p);
        else await this.runImport(() => api.importFolder(p));
      }
    }).catch(() => {});
  }

  private async importFolder() {
    const dir = await open({ directory: true, title: "Scegli la cartella da importare" });
    if (typeof dir === "string") await this.runImport(() => api.importFolder(dir));
  }

  private async importApple(path?: string, choose = false) {
    let p = path ?? (choose ? null : await api.appleLibraryPath());
    if (!p) p = await this.pickAppleLibrary();
    if (!p) return;
    const report = await this.runImport(() => api.importApple(p));
    if (report) {
      const r = report;
      let msg = `Album: ${r.albums} · Live Photo: ${r.live_photos} · Foto modificate: ${r.edited}`;
      if (r.missing_originals) {
        msg += `\n\n${r.missing_originals} originali non sono sul disco (probabilmente in iCloud con "Ottimizza spazio"). ` +
          `In Foto → Impostazioni → iCloud scegli "Scarica originali su questo Mac" e ripeti l'import: verranno aggiunti solo i mancanti.`;
      }
      dialog.alert("Import da Apple Foto completato", msg);
    }
  }

  /** Se qualche file non è stato importato, dice quali e perché. */
  private async reportImportErrors(res: unknown) {
    const p = (res as { progress?: Progress } | null)?.progress ?? (res as Progress | null);
    if (!p || !p.failed) return;
    const list = p.errors.slice(0, 8).join("\n");
    const more = p.failed > 8 ? `\n… e altri ${fmtInt(p.failed - 8)}` : "";
    const where = p.log_file ? `\n\nL'elenco completo è nel registro: ${p.log_file}` : "";
    const buttons = [{ label: "Copia elenco" }, ...(p.log_file ? [{ label: "Mostra il registro" }] : []), { label: "OK", primary: true }];
    const i = await dialog.choose(`${fmtInt(p.failed)} file non importati`, `${list}${more}${where}`, buttons);
    const label = buttons[i]?.label;
    if (label === "Copia elenco") {
      const text = p.log_file ? await fetchLogText(p) : p.errors.join("\n");
      await navigator.clipboard.writeText(text).catch(() => {});
      dialog.alert("Elenco copiato", "Incollalo dove ti serve, ad esempio in una segnalazione su GitHub.");
    } else if (label === "Mostra il registro" && p.log_file) {
      api.reveal(p.log_file).catch((e) => dialog.alert("Impossibile mostrare il file", String(e)));
    }
  }

  private async runImport<T>(fn: () => Promise<T>): Promise<T | null> {
    if (this.importing) return null;
    this.importing = true;
    this.renderToolbar();
    const bar = h("div", { class: "bar-fill" });
    const label = h("div", { class: "imp-label" }, "Preparazione…");
    const detail = h("div", { class: "muted imp-detail" });
    const panel = h("div", { class: "import-panel" }, label, h("div", { class: "bar" }, bar), detail,
      h("button", { class: "btn", onclick: () => api.cancelImport() }, "Interrompi"));
    document.body.append(panel);
    let lastRefresh = 0;
    let refreshing = false;
    let un: (() => void) | undefined;
    try {
    un = await api.onImportProgress((p: Progress) => {
      const pct = p.total ? (100 * p.done) / p.total : 0;
      bar.style.width = `${pct}%`;
      label.textContent = `${p.phase} ${p.total ? `${fmtInt(p.done)} / ${fmtInt(p.total)}` : ""}`;
      const saved = p.bytes_in ? Math.round(100 * (1 - p.bytes_stored / p.bytes_in)) : 0;
      detail.textContent = `${p.imported} nuovi · ${p.duplicates} già presenti${p.skipped ? ` · ${p.skipped} eliminati in passato` : ""} · ${p.failed} errori · ${formatBytes(p.bytes_in)} → ${formatBytes(p.bytes_stored)}${saved > 0 ? ` (−${saved}%)` : ""}`;
      // Aggiorna la griglia ogni tanto durante l'import.
      if (!refreshing && Date.now() - lastRefresh > IMPORT_REFRESH_MS && this.view.kind !== "map") {
        refreshing = true;
        this.refresh(true).finally(() => { refreshing = false; lastRefresh = Date.now(); });
      }
    });
      const res = await fn();
      this.reportImportErrors(res);
      return res;
    } catch (e) {
      dialog.alert("Import non riuscito", String(e));
      return null;
    } finally {
      un?.();
      panel.remove();
      this.importing = false;
      await this.loadAlbums();
      await this.refresh(true);
    }
  }
}

new App().start();

/** Testo da copiare: gli errori (tutti quelli mostrati) con un riepilogo. */
async function fetchLogText(p: Progress): Promise<string> {
  return `PhotoApp — ${p.failed} file non importati\n${p.errors.join("\n")}${p.failed > p.errors.length ? `\n… elenco completo in ${p.log_file}` : ""}`;
}
