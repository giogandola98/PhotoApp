import { open } from "@tauri-apps/plugin-dialog";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { api, h, formatBytes, fmtInt, type Album, type FilterName, type GridItem, type LibraryInfo, type Progress } from "./api";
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
  | { kind: "ids"; ids: number[]; title: string };

const FILTERS: { filter: FilterName; label: string; icon: IconName }[] = [
  { filter: "all", label: "Libreria", icon: "library" },
  { filter: "favorites", label: "Preferiti", icon: "heart" },
  { filter: "videos", label: "Video", icon: "video" },
  { filter: "raw", label: "RAW", icon: "raw" },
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

    this.info = await api.libraryInfo();
    if (!this.info) {
      const offline = await api.offlineLibrary();
      return offline ? this.offline(offline) : this.welcome();
    }
    await this.loadAlbums();
    this.go(this.view);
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
    return a.kind === b.kind && (a.kind !== "filter" || a.filter === (b as typeof a).filter) && (a.kind !== "album" || a.id === (b as typeof a).id);
  }

  async go(v: View) {
    if (!this.sameView(v, this.view) || v.kind === "ids") this.grid.clearSelection();
    this.view = v;
    this.renderSidebar();
    if (v.kind === "map") {
      this.renderToolbar();
      const map = await this.getMap();
      if (this.view !== v) return;
      this.content.replaceChildren(map.el);
      await map.show();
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
    // Solo la risposta più recente conta: click rapidi o aggiornamenti durante
    // l'import non devono mostrare la vista sbagliata.
    const seq = ++this.refreshSeq;
    let items: GridItem[];
    if (view.kind === "album") items = await api.grid("all", view.id);
    else if (view.kind === "ids") items = await api.gridIds(view.ids);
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
    this.grid.setItems(items, { headers: !this.inTrash, keepScroll });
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
    lib.append(this.navItem("Mappa", "globe", v.kind === "map", () => this.go({ kind: "map" })));
    const other = h("div", { class: "nav-section" }, h("div", { class: "nav-title" }, "Altro"));
    for (const f of OTHER) other.append(this.navItem(f.label, f.icon, this.sameView(v, { kind: "filter", filter: f.filter }), () => this.go({ kind: "filter", filter: f.filter })));

    const albums = h("div", { class: "nav-section" },
      h("div", { class: "nav-title" }, "Album", h("button", { class: "nav-add", title: "Nuovo album", onclick: () => this.newAlbum() }, icon("plus", 15))));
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
        // Drop di foto dalla griglia sull'album.
        item.addEventListener("dragover", (e) => { if (!a.is_folder) { e.preventDefault(); item.classList.add("drop"); } });
        item.addEventListener("dragleave", () => item.classList.remove("drop"));
        item.addEventListener("drop", async (e) => {
          e.preventDefault(); item.classList.remove("drop");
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
    if (v.kind === "album") return this.albums.find((a) => a.id === v.id)?.name ?? "Album";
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
  private zoomInput = h("input", { type: "range", min: String(MIN_THUMB), max: String(MAX_THUMB), class: "zoom", title: "Dimensione miniature" });

  private buildToolbar() {
    this.zoomInput.addEventListener("input", () => this.grid.setSize(parseFloat(this.zoomInput.value)));
    this.toolbar.replaceChildren(
      h("div", { class: "tb-title", "data-tauri-drag-region": "" }, this.tbTitle, this.tbCount),
      this.zoomInput,
      this.tbActions,
    );
  }

  private renderToolbar() {
    if (!this.toolbar.contains(this.tbTitle)) this.buildToolbar();
    const n = this.grid.selectedIds().length;
    const isMap = this.view.kind === "map";
    this.tbTitle.textContent = this.viewTitle();
    this.tbCount.textContent = isMap ? "" : n ? `${fmtInt(n)} selezionati` : `${fmtInt(this.grid.length)} elementi`;
    this.zoomInput.hidden = isMap;
    if (document.activeElement !== this.zoomInput) this.zoomInput.value = String(this.grid.targetSize);
    const key = `${isMap}|${n > 0}|${this.inTrash}|${this.importing}|${this.grid.length > 0}`;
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
    entries.push("-", ["Verifica integrità della libreria…", () => this.verify()]);
    this.menu(e, entries);
  }

  /** Ricontrolla che ogni originale sia ancora identico a quello importato. */
  private async verify() {
    if (this.importing) return;
    const wait = h("div", { class: "import-panel" }, h("div", { class: "imp-label" }, "Verifica degli originali in corso…"));
    document.body.append(wait);
    try {
      const bad = await api.verify();
      dialog.alert(bad.length ? "Attenzione: originali danneggiati" : "Libreria integra",
        bad.length
          ? `${bad.length} originali mancano o non corrispondono più a quelli importati (disco danneggiato o file rimossi):\n${bad.slice(0, 10).join("\n")}${bad.length > 10 ? `\n… e altri ${bad.length - 10}` : ""}\n\nConserva i file di partenza o un backup del disco: sono l'unica copia integra di queste foto.`
          : "Tutti gli originali sono identici bit per bit a quelli importati.");
    } catch (e) {
      dialog.alert("Verifica non riuscita", String(e));
    } finally {
      wait.remove();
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
    if (v.kind === "album") entries.push(["Rimuovi dall'album", () => this.act(() => api.removeFromAlbum(v.id, sel), true)]);
    entries.push(
      "-",
      v.kind === "filter" && v.filter === "hidden" ? ["Mostra", () => this.hide(false)] : ["Nascondi", () => this.hide(true)],
      ["Esporta originali…", () => this.exportSel(sel)],
      ["Esporta con le modifiche (JPEG)…", () => this.exportSel(sel, true)],
      "-",
      ...(this.inTrash
        ? [["Ripristina", () => this.trashSel(true)], ["Elimina definitivamente…", () => this.purge(false)]] as MenuEntry[]
        : [["Elimina", () => this.trashSel(false)]] as MenuEntry[]),
    );
    this.menu(e, entries);
  }

  private albumMenu(e: MouseEvent, a: Album) {
    this.menu(e, [
      ["Rinomina…", async () => {
        const n = (await dialog.prompt("Rinomina album", a.name, { ok: "Rinomina" }))?.trim();
        if (n) await this.act(() => api.renameAlbum(a.id, n), true);
      }],
      ["Elimina album", async () => {
        if (!(await dialog.confirm(`Eliminare l'album «${a.name}»?`, "Le foto restano nella libreria: si elimina solo l'album.", "Elimina", true))) return;
        if (this.view.kind === "album" && this.view.id === a.id) this.view = { kind: "filter", filter: "all" };
        await this.act(() => api.deleteAlbum(a.id), true);
      }],
    ]);
  }

  private async newAlbum(): Promise<number | null> {
    const name = (await dialog.prompt("Nuovo album", "", { placeholder: "Nome dell'album", ok: "Crea" }))?.trim();
    if (!name) return null;
    try {
      const id = await api.createAlbum(name);
      await this.loadAlbums();
      return id;
    } catch (e) {
      dialog.alert("Impossibile creare l'album", String(e));
      return null;
    }
  }

  private async exportSel(ids: number[], edited = false) {
    const dir = await open({ directory: true, title: edited ? "Esporta le foto modificate in…" : "Esporta gli originali in…" });
    if (typeof dir !== "string") return;
    try {
      const r = edited ? await api.exportEdited(ids, dir) : await api.export(ids, dir);
      const n = r.done;
      const msg = edited
        ? `${n} elementi esportati. Le foto modificate sono JPEG a piena risoluzione; le altre sono gli originali identici.`
        : `${n} originali esportati, identici bit per bit a quelli importati.`;
      if (r.errors.length) {
        const shown = r.errors.slice(0, 10).join("\n");
        const more = r.errors.length > 10 ? `\n… e altri ${r.errors.length - 10}` : "";
        dialog.alert("Esportazione completata con errori", `${msg}\n\n${r.errors.length} non esportati:\n${shown}${more}`);
      } else {
        dialog.alert("Esportazione completata", msg);
      }
    } catch (e) { dialog.alert("Esportazione non riuscita", String(e)); }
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
  private reportImportErrors(res: unknown) {
    const p = (res as { progress?: Progress } | null)?.progress ?? (res as Progress | null);
    if (!p || !p.failed) return;
    const list = p.errors.slice(0, 8).join("\n");
    dialog.alert(`${fmtInt(p.failed)} file non importati`, `${list}${p.errors.length > 8 ? "\n…" : ""}`);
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
