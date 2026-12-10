import { open } from "@tauri-apps/plugin-dialog";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { api, h, media, formatBytes, fmtInt, fmtShortDate, fmtList, keyCode, type Album, type FilterName, type GridData, type LibraryInfo, type Progress, type ExportOptions, type ExportProgress, type AlbumSort } from "./api";
import { Grid, MIN_THUMB, MAX_THUMB } from "./grid";
import { icon, type IconName } from "./icons";
import { dialog } from "./dialog";
import { applyTheme, loadTheme, themePicker, THEMES, themeLabel } from "./theme";
import { initLang, t, type Key } from "./i18n";
import { Viewer, type ChangeKind } from "./viewer";
import { menu, type MenuEntry } from "./menu";
import { Jobs, notice } from "./jobs";
import { People } from "./people";
import { askDate, askShift } from "./dates";
import { beginDrag, dropTarget } from "./dnd";
import { getPref, setPref } from "./prefs";
import { sameView, navKey, type View } from "./view";
// La mappa (MapLibre, ~1 MB) si carica solo quando serve.
import type { PhotoMap } from "./map";

applyTheme(loadTheme());

/** Ogni quanto aggiornare la griglia durante un import (ms): più spesso con poche foto. */
const importRefreshMs = (items: number) => Math.min(30000, 4000 + items * 0.05);
/** Dopo quanto tempo fuori vista la mappa si libera (WebGL e tessere in memoria). */
const MAP_IDLE_MS = 60_000;
const noop = () => {};

const FILTERS: { filter: FilterName; label: Key; icon: IconName }[] = [
  { filter: "all", label: "nav.library", icon: "library" },
  { filter: "favorites", label: "nav.favorites", icon: "heart" },
  { filter: "videos", label: "nav.videos", icon: "video" },
  { filter: "raw", label: "nav.raw", icon: "raw" },
  { filter: "screenshots", label: "nav.screenshots", icon: "screenshot" },
];
const OTHER: { filter: FilterName; label: Key; icon: IconName }[] = [
  { filter: "hidden", label: "nav.hidden", icon: "hidden" },
  { filter: "trash", label: "nav.trash", icon: "trash" },
];

/** Opzioni di `act()`: cosa aggiornare dopo un'azione riuscita. */
interface ActOpts {
  /** Rilegge gli album (nomi, conteggi). */
  albums?: boolean;
  /** Rilegge subito le informazioni della libreria (la cache delle immagini può essere cambiata). */
  info?: boolean;
  /** Aggiornamento sul posto della griglia, al posto di ricaricare la vista. */
  local?: () => void;
  /** `false`: la vista non cambia (es. aggiunta a un album). */
  refresh?: boolean;
}

/** Cartella + nome, con il separatore del percorso scelto (anche Windows). */
function joinPath(dir: string, name: string): string {
  const sep = dir.includes("\\") && !dir.includes("/") ? "\\" : "/";
  return `${dir.replace(/[\\/]+$/, "")}${sep}${name}`;
}

class App {
  private root = document.getElementById("app")!;
  private sidebar = h("nav", { class: "sidebar" });
  private toolbar = h("header", { class: "toolbar", "data-tauri-drag-region": "" });
  readonly content = h("main", { class: "content" });
  private grid = new Grid();
  private mapP?: Promise<PhotoMap>;
  private mapIdleTimer = 0;
  private viewer = new Viewer();
  view: View = { kind: "filter", filter: "all" };
  private albums: Album[] = [];
  private info: LibraryInfo | null = null;
  private jobs = new Jobs();
  private people = new People(this);
  /** Avanzamento dell'analisi dei volti, mostrato in fondo alla barra laterale. */
  private facesLine = "";
  private appleP?: Promise<string | null>;

  async start() {
    this.root.append(h("div", { class: "shell" }, this.sidebar, h("div", { class: "main" }, this.toolbar, this.content)), this.viewer.el);
    document.body.append(this.jobs.panels);
    this.jobs.onChange = () => this.renderToolbar();
    this.grid.onOpen = (i) => this.openViewer(i);
    this.grid.onSelect = () => this.renderToolbar();
    this.grid.onContext = (e, i) => this.contextMenu(e, i);
    // Il cuore della cella è già aggiornato: si salva e basta.
    this.grid.onFavorite = (id, v) => this.favoriteIds([id], v, true);
    this.viewer.peek = (id) => this.grid.peek(id);
    this.viewer.onClose = (changes) => { void this.afterViewer(changes); this.grid.el.focus(); };
    this.viewer.onShowOnMap = async (lat, lon) => { await this.go({ kind: "map" }); (await this.getMap()).flyTo(lat, lon); };
    this.bindToolbar();
    this.buildToolbar();
    this.setupDragDrop();
    api.onMenuExportLibrary(() => this.exportLibrary()).catch(noop);

    api.onIntegrityWarning((bad) => {
      void dialog.alert(t("integrity.title"), t("integrity.msg", { count: bad }));
    }).catch(noop);
    api.onFacesProgress((p) => {
      if (p.phase === "scan") this.facesLine = p.total ? t("faces.progressScan", { done: p.done, total: p.total }) : "";
      else if (p.phase === "download") this.facesLine = t("faces.progressDownload", { pct: Math.min(100, Math.round((100 * p.done) / Math.max(1, p.total))) });
      else this.facesLine = "";
      if (p.phase === "error" && p.message) void dialog.alert(t("faces.title"), p.message);
      this.renderSidebarFooter();
      // Le persone compaiono mentre l'analisi procede.
      if ((p.phase === "done" || p.phase === "scan") && this.view.kind === "people") this.people.throttled();
    }).catch(noop);
    // Controllo aggiornamenti poco dopo l'avvio, senza disturbare se non c'è rete.
    setTimeout(() => this.checkUpdates(false), 8000);
    try {
      this.info = await api.libraryInfo();
      if (!this.info) {
        const offline = await api.offlineLibrary();
        return offline ? this.offline(offline) : await this.welcome();
      }
      // Album e griglia in parallelo (le statistiche sono già arrivate).
      await Promise.all([this.loadAlbums(false), this.go(this.view)]);
    } catch (e) {
      void dialog.alert(t("common.loadFailed"), String(e));
    }
  }

  /** Percorso della libreria di Apple Foto (si chiede una volta sola). */
  private appleLibrary(): Promise<string | null> {
    return (this.appleP ??= api.appleLibraryPath().catch(() => null));
  }

  /** Nuova versione su GitHub: chiede se installarla (scarica, installa, riavvia). */
  private async checkUpdates(manual: boolean) {
    let up: Awaited<ReturnType<typeof api.checkUpdate>>;
    try {
      up = await api.checkUpdate();
    } catch (e) {
      if (manual) void dialog.alert(t("update.checkFailed"), String(e));
      return;
    }
    if (!up) {
      if (manual) void dialog.alert(t("update.none"), t("update.noneMsg"));
      return;
    }
    if (!manual && getPref("updateSkip") === up.version) return;
    const notes = up.notes ? `\n\n${up.notes.slice(0, 600)}` : "";
    const i = await dialog.choose(t("update.available", { version: up.version }),
      `${t("update.ask")}${notes}`,
      [{ label: t("update.skip") }, { label: t("update.later") }, { label: t("update.install"), primary: true }]);
    if (i === 0) setPref("updateSkip", up.version);
    // L'installazione riavvia l'app: non durante un import, un export o una verifica.
    if (i !== 2 || !this.jobs.canStart("any")) return;
    const label = t("update.downloading", { version: up.version });
    const panel = this.jobs.panel(label);
    const un = await api.onUpdateProgress((got, total) => {
      if (total) panel.set(got, total, label);
    });
    try {
      await api.installUpdate();
    } catch (e) {
      void dialog.alert(t("update.failed"), String(e));
    } finally {
      un();
      panel.el.remove();
    }
  }

  /** L'ultima libreria non è raggiungibile: non proporre di crearne una nuova. */
  private offline(path: string) {
    const retry = async () => {
      try {
        this.info = await api.openLibrary(path, false);
        await this.loadAlbums();
        await this.go({ kind: "filter", filter: "all" });
      } catch {
        void dialog.alert(t("offline.retryFailed"), t("offline.retryFailedMsg", { path }));
      }
    };
    this.sidebar.replaceChildren();
    this.toolbar.replaceChildren();
    this.content.replaceChildren(
      h("div", { class: "welcome" },
        h("img", { src: "/icon.svg", class: "welcome-icon" }),
        h("h1", {}, t("offline.title")),
        h("p", {}, t("offline.msg")),
        h("p", { class: "muted" }, path),
        h("div", { class: "row" },
          h("button", { class: "btn primary", onclick: retry }, t("common.retry")),
          h("button", { class: "btn", onclick: () => this.welcome() }, t("offline.useOther"))),
      ),
    );
  }

  // ---------- Schermata iniziale ----------

  /** Primo avvio, oppure `switching`: cambio di libreria da quella aperta. */
  private async welcome(switching = false) {
    const def = await api.defaultLibraryPath().catch(() => "");
    const apple = switching ? null : await this.appleLibrary();
    const pathInput = h("input", { class: "path-input", value: def, spellcheck: false });
    const create = async (mustExist = false) => {
      // Un import, export o verifica in corso lavora sulla libreria aperta.
      if (switching && !this.jobs.canStart("any")) return;
      try {
        this.info = await api.openLibrary(pathInput.value, !mustExist);
        this.grid.clearSelection();
        await this.loadAlbums();
        await this.go({ kind: "filter", filter: "all" });
      } catch (e) {
        void dialog.alert(t("welcome.openFailed"), String(e));
        return;
      }
      if (apple && await dialog.confirm(t("welcome.importAppleQ"), t("welcome.importAppleMsg"), t("common.import"))) void this.importApple(apple);
    };
    const back = this.view;
    if (!switching) this.sidebar.replaceChildren();
    this.toolbar.replaceChildren();
    this.content.replaceChildren(
      h("div", { class: "welcome" },
        h("img", { src: "/icon.svg", class: "welcome-icon" }),
        h("h1", {}, switching ? t("welcome.switchTitle") : t("welcome.title")),
        h("p", {}, t("welcome.intro")),
        switching ? h("p", { class: "muted" }, t("welcome.current", { path: this.info?.path ?? "" })) : null,
        switching ? null : h("div", { class: "field" }, t("welcome.appearance"), themePicker()),
        h("label", { class: "field" }, t("welcome.location"), h("div", { class: "row" }, pathInput,
          h("button", { class: "btn", onclick: async () => {
            const dir = await open({ directory: true, title: t("welcome.pickCreateDir") });
            if (typeof dir === "string") pathInput.value = joinPath(dir, "PhotoApp.photoapp");
          } }, t("common.choose")))),
        h("div", { class: "row" },
          h("button", { class: "btn primary", onclick: () => create() }, t("welcome.create")),
          h("button", { class: "btn", onclick: async () => {
            const dir = await open({ directory: true, title: t("welcome.pickOpen") });
            if (typeof dir === "string") { pathInput.value = dir; void create(true); }
          } }, t("welcome.openExisting")),
          switching ? h("button", { class: "btn", onclick: () => { this.renderSidebar(); void this.go(back); } }, t("common.cancel")) : null),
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

  private albumsKey = "";
  /** Rilegge gli album; la barra laterale si ricostruisce solo se sono cambiati. */
  private async loadAlbums(withInfo = true) {
    const [albums, info] = await Promise.all([api.albums(), withInfo ? api.libraryInfo() : Promise.resolve(this.info)]);
    this.albums = albums;
    this.setInfo(info);
    const key = JSON.stringify(albums);
    if (key !== this.albumsKey || !this.sidebar.querySelector(".nav-scroll")) {
      this.albumsKey = key;
      this.renderSidebar();
    } else {
      this.renderSidebarFooter();
    }
    if (this.view.kind === "album") this.renderToolbar();
  }

  private epochSeen = -1;
  /** Nuove informazioni sulla libreria: statistiche e, se la cache è cambiata, immagini. */
  private setInfo(i: LibraryInfo | null) {
    this.info = i;
    this.renderSidebarFooter();
    // api.libraryInfo() ha già aggiornato il token delle immagini: la griglia le richiede.
    if (this.epochSeen !== -1 && this.epochSeen !== media.epoch) this.grid.render();
    this.epochSeen = media.epoch;
  }

  /** Rilegge subito le informazioni (dopo eliminazioni, ripristini, verifica). */
  private async reloadInfo() {
    try { this.setInfo(await api.libraryInfo()); } catch { /* restano quelle di prima */ }
  }

  private statsTimer = 0;
  /** Statistiche della barra laterale: una sola lettura dopo una raffica di azioni. */
  private statsSoon() {
    clearTimeout(this.statsTimer);
    this.statsTimer = window.setTimeout(() => void this.reloadInfo(), 700);
  }

  async go(v: View) {
    if (!sameView(v, this.view) || v.kind === "ids") this.grid.clearSelection();
    this.view = v;
    if (v.kind !== "search" && this.searchInput.value) { this.searchInput.value = ""; this.beforeSearch = null; }
    this.markActive();
    this.mapIdle(v.kind !== "map");
    try {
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
        await this.people.show();
        return;
      }
    } catch (e) {
      if (this.view === v) void dialog.alert(t("common.loadFailed"), String(e));
      return;
    }
    if (this.grid.el.parentElement !== this.content || this.content.childElementCount > 1) this.content.replaceChildren(this.grid.el);
    await this.refresh(false);
    // Mentre si scrive nella ricerca il focus resta nel campo.
    if (document.activeElement !== this.searchInput) this.grid.el.focus();
  }

  /** Mappa fuori vista: dopo un minuto si libera; tornandoci si annulla. */
  private mapIdle(away: boolean) {
    clearTimeout(this.mapIdleTimer);
    if (!away || !this.mapP) return;
    this.mapIdleTimer = window.setTimeout(() => {
      if (this.view.kind !== "map") void this.mapP?.then((m) => m.destroy());
    }, MAP_IDLE_MS);
  }

  private refreshSeq = 0;
  /** `refreshSeq` della lettura della vista in corso (0: nessuna). */
  private refreshing = 0;
  private async refresh(keepScroll: boolean) {
    const view = this.view;
    try {
      if (view.kind === "map") { await (await this.getMap()).show(); return; }
      if (view.kind === "people") { await this.people.show(); return; }
    } catch (e) {
      if (this.view === view) void dialog.alert(t("common.loadFailed"), String(e));
      return;
    }
    // Solo la risposta più recente conta: click rapidi o aggiornamenti durante
    // l'import non devono mostrare la vista sbagliata.
    const seq = ++this.refreshSeq;
    this.refreshing = seq;
    let items: GridData;
    try {
      if (view.kind === "album") items = await api.grid("all", view.id);
      else if (view.kind === "ids") items = await api.gridIds(view.ids);
      else if (view.kind === "search") items = await api.search(view.query);
      else if (view.kind === "person") items = await api.personGrid(view.id);
      else items = await api.grid(view.filter);
    } catch (e) {
      if (seq === this.refreshSeq && view === this.view) void dialog.alert(t("common.loadFailed"), String(e));
      return;
    } finally {
      if (this.refreshing === seq) this.refreshing = 0;
    }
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
      ? (ids, before) => { void this.act(() => api.reorderAlbum(album.id, ids, before), { albums: true }); }
      : null;
    this.grid.setItems(items, { headers: !this.inTrash && !manual, keepScroll });
    if (!items.n) this.content.append(this.emptyState());
    this.renderToolbar();
  }

  private emptyState() {
    const msg = this.view.kind === "filter" && this.view.filter === "all"
      ? h("div", { class: "empty" }, h("h2", {}, t("empty.libraryTitle")), h("p", {}, t("empty.libraryMsg")),
          h("div", { class: "row" },
            h("button", { class: "btn primary", onclick: () => this.importFolder() }, t("empty.importFolder")),
            h("button", { class: "btn", onclick: () => this.importApple() }, t("empty.importApple"))))
      : this.inTrash
        ? h("div", { class: "empty" }, h("h2", {}, t("empty.trashTitle")), h("p", {}, t("empty.trashMsg")))
        : this.view.kind === "search"
          ? h("div", { class: "empty" }, h("h2", {}, t("empty.searchTitle")), h("p", {}, t("empty.searchMsg")))
          : this.view.kind === "filter" && this.view.filter === "screenshots"
            ? h("div", { class: "empty" }, h("h2", {}, t("empty.screenshotsTitle")), h("p", {}, t("empty.screenshotsMsg")))
            : h("div", { class: "empty" }, h("p", {}, t("empty.none")));
    return msg;
  }

  private openViewer(index: number) {
    this.viewer.open(this.grid.ids(), index, { inTrash: this.inTrash });
  }

  // ---------- Barra laterale ----------

  private navItem(label: string, ic: IconName, key: string, onclick: () => void, extra?: HTMLElement) {
    const active = key === navKey(this.view);
    return h("button", { class: `nav-item${active ? " active" : ""}`, "data-nav": key, onclick }, h("span", { class: "nav-icon" }, icon(ic)), h("span", { class: "nav-label" }, label), extra ?? null);
  }

  /** Evidenzia la voce attiva senza ricostruire la barra (e senza perderne lo scroll). */
  private markActive() {
    if (!this.sidebar.querySelector(".nav-scroll")) { this.renderSidebar(); return; }
    const key = navKey(this.view);
    for (const el of this.sidebar.querySelectorAll<HTMLElement>("[data-nav]")) el.classList.toggle("active", el.dataset.nav === key);
  }

  /** L'album o la cartella e tutto ciò che contiene (dove non lo si può spostare). */
  private subtree(id: number): Set<number> {
    const inside = new Set<number>([id]);
    let grew = true;
    while (grew) {
      grew = false;
      for (const x of this.albums) if (x.parent_id !== null && inside.has(x.parent_id) && !inside.has(x.id)) { inside.add(x.id); grew = true; }
    }
    return inside;
  }

  private renderSidebar() {
    const scrollTop = this.sidebar.querySelector(".nav-scroll")?.scrollTop ?? 0;
    const lib = h("div", { class: "nav-section" }, h("div", { class: "nav-title" }, t("nav.photos")));
    for (const f of FILTERS) lib.append(this.navItem(t(f.label), f.icon, `f:${f.filter}`, () => this.go({ kind: "filter", filter: f.filter })));
    lib.append(this.navItem(t("nav.people"), "people", "people", () => this.go({ kind: "people" })));
    lib.append(this.navItem(t("nav.map"), "globe", "map", () => this.go({ kind: "map" })));
    const other = h("div", { class: "nav-section" }, h("div", { class: "nav-title" }, t("nav.other")));
    for (const f of OTHER) other.append(this.navItem(t(f.label), f.icon, `f:${f.filter}`, () => this.go({ kind: "filter", filter: f.filter })));

    const albums = h("div", { class: "nav-section" },
      h("div", { class: "nav-title" }, t("nav.albums"), h("button", { class: "nav-add", title: t("nav.newAlbumOrFolder"), onclick: (e: MouseEvent) => {
        e.stopPropagation();
        menu(e, [[t("album.new"), () => this.newAlbum()], [t("album.newFolder"), () => this.newAlbum(null, true)]]);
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
        const item = this.navItem(a.name, a.is_folder ? "folder" : "album", a.is_folder ? "" : `a:${a.id}`,
          () => (a.is_folder ? null : this.go({ kind: "album", id: a.id })),
          a.is_folder ? undefined : h("span", { class: "nav-count" }, String(a.count)));
        item.style.paddingLeft = `${10 + depth * 14}px`;
        item.addEventListener("contextmenu", (e) => { e.preventDefault(); this.albumMenu(e, a); });
        // Album e cartelle si trascinano dentro una cartella; le foto su un album.
        item.addEventListener("pointerdown", (e) => beginDrag(e, () => ({ data: { kind: "album", ids: [a.id] }, label: a.name })));
        dropTarget(item, {
          over: (d) => {
            const ok = d.kind === "album" ? a.is_folder && !this.subtree(d.ids[0]).has(a.id) && this.albums.find((x) => x.id === d.ids[0])?.parent_id !== a.id : !a.is_folder;
            item.classList.toggle("drop", ok);
            return ok;
          },
          leave: () => item.classList.remove("drop"),
          drop: (d) => {
            if (d.kind === "album") void this.act(() => api.moveAlbum(d.ids[0], a.id), { albums: true, refresh: false });
            else void this.act(() => api.addToAlbum(a.id, d.ids), { albums: true, refresh: false });
          },
        });
        albums.append(item);
        addLevel(a.id, depth + 1);
      }
    };
    addLevel(null, 0);

    const scroll = h("div", { class: "nav-scroll" }, lib, albums, other);
    this.sidebar.replaceChildren(h("div", { class: "sidebar-drag", "data-tauri-drag-region": "" }), scroll, h("div", { class: "sidebar-footer" }));
    scroll.scrollTop = scrollTop;
    this.renderSidebarFooter();
  }

  private renderSidebarFooter() {
    const f = this.sidebar.querySelector(".sidebar-footer");
    if (!f || !this.info) return;
    const s = this.info.stats;
    const saved = s.orig_bytes - s.stored_bytes;
    f.replaceChildren(
      h("div", {}, t("footer.items", { count: s.assets, size: formatBytes(s.stored_bytes) })),
      saved > 0 ? h("div", { class: "muted" }, t("footer.saved", { size: formatBytes(saved), pct: Math.round((100 * saved) / s.orig_bytes) })) : "",
      this.facesLine ? h("div", { class: "muted" }, this.facesLine) : "",
      h("div", { class: "row footer-links" },
        h("button", { class: "link", title: this.info.path, onclick: () => this.switchLibrary() }, t("footer.switchLibrary")),
        h("button", { class: "link", onclick: (e: MouseEvent) => { e.stopPropagation(); this.themeMenu(e); } }, t("footer.appearance", { theme: themeLabel(loadTheme()) }))),
    );
  }

  /** Cambio di libreria: non mentre un'operazione lavora su quella aperta. */
  private switchLibrary() {
    if (this.jobs.canStart("any")) void this.welcome(true);
  }

  // ---------- Toolbar ----------

  private viewTitle(): string {
    const v = this.view;
    if (v.kind === "map") return t("nav.map");
    if (v.kind === "ids") return v.title;
    if (v.kind === "search") return t("view.search");
    if (v.kind === "album") return this.albums.find((a) => a.id === v.id)?.name ?? t("view.album");
    if (v.kind === "people") return t("nav.people");
    if (v.kind === "person") return this.people.nameOf(v.id) ?? t("common.unnamed");
    const f = [...FILTERS, ...OTHER].find((f) => f.filter === v.filter);
    return f ? t(f.label) : t("nav.photos");
  }

  /** Per la vista Persone: cambia la vista attuale senza ricaricarla. */
  setView(v: View) { this.view = v; }

  /**
   * Esegue un'azione sulla libreria e segnala gli errori. Se riesce, la
   * griglia si aggiorna sul posto con `local` (senza rileggere migliaia di
   * elementi), resta com'è con `refresh: false`, altrimenti si ricarica la
   * vista. Si ricarica comunque se l'azione fallisce, se nel frattempo si è
   * cambiata vista o se una lettura della vista partita prima dell'azione
   * avrebbe riportato elementi tolti. Le statistiche si aggiornano con calma.
   */
  async act(fn: () => Promise<unknown>, opts: ActOpts = {}) {
    const view = this.view;
    let ok = true;
    try { await fn(); } catch (e) { ok = false; void dialog.alert(t("common.opFailed"), String(e)); }
    const stale = this.refreshing !== 0;
    if (stale) this.refreshSeq++; // la sua risposta non va mostrata
    if (opts.info) await this.reloadInfo();
    if (opts.albums) await this.loadAlbums(false).catch(noop);
    this.statsSoon();
    if (ok && !stale && view === this.view) {
      if (opts.local) { opts.local(); return; }
      if (opts.refresh === false) return;
    }
    await this.refresh(true);
  }

  private sel() { return this.grid.selectedIds(); }
  private get inFavorites() { return this.view.kind === "filter" && this.view.filter === "favorites"; }
  private get inTrash() { return this.view.kind === "filter" && this.view.filter === "trash"; }

  /** Toglie elementi dalla griglia e, nella vista "luogo" della mappa, anche dal suo elenco. */
  private removeFromView(ids: number[]) {
    const v = this.view;
    if (v.kind === "ids") { const gone = new Set(ids); v.ids = v.ids.filter((x) => !gone.has(x)); }
    this.grid.remove(ids);
  }

  /** `painted`: il cuore nella griglia è già stato aggiornato. */
  private favoriteIds(ids: number[], v: boolean, painted = false) {
    if (!painted) this.grid.patch(ids, { fav: v });
    const leave = this.inFavorites && !v;
    return this.act(() => api.setFavorite(ids, v), { local: () => { if (leave) this.grid.remove(ids); } });
  }
  private favorite(v: boolean) { return this.favoriteIds(this.sel(), v); }
  /** Nascondere, eliminare o ripristinare: in ogni vista gli elementi escono dalla griglia. */
  private hide(v: boolean) {
    const s = this.sel();
    return this.act(() => api.setHidden(s, v), { albums: true, local: () => this.removeFromView(s) });
  }
  private trashSel(restore: boolean) {
    const s = this.sel();
    return this.act(() => api.trash(s, restore), { albums: true, info: restore, local: () => this.removeFromView(s) });
  }

  /** Dopo il visualizzatore: si aggiorna solo ciò che è cambiato. */
  private async afterViewer(changes: Map<number, Set<ChangeKind>>) {
    if (!changes.size) return;
    this.statsSoon();
    const has = (k: ChangeKind) => [...changes.values()].some((s) => s.has(k));
    if (has("trash")) void this.loadAlbums(false).catch(noop);
    // Data cambiata (l'ordine può cambiare), preferiti tolti nella vista
    // Preferiti, volti corretti nella vista di una persona: si ricarica.
    if (has("date") || (this.inFavorites && has("fav")) || (this.view.kind === "person" && has("other"))) {
      await this.refresh(true);
      return;
    }
    const trashed = [...changes].filter(([, s]) => s.has("trash")).map(([id]) => id);
    const changed = [...changes].filter(([, s]) => !s.has("trash") && (s.has("fav") || s.has("edit"))).map(([id]) => id);
    if (trashed.length) this.removeFromView(trashed);
    if (changed.length) {
      try { this.grid.update(await api.gridIds(changed)); } catch { await this.refresh(true); }
    }
  }

  /** Eliminazione definitiva della selezione (dal cestino) o di tutto il cestino. */
  private async purge(all: boolean) {
    const ids = this.sel();
    const n = all ? this.grid.length : ids.length;
    if (!n) return;
    const ok = await dialog.confirm(
      all ? t("purge.emptyQ") : t("purge.q", { count: n }),
      t("purge.msg"),
      t("purge.ok"), true);
    if (!ok) return;
    let res: [number, number] = [0, 0];
    const gone = all ? this.grid.ids().slice() : ids;
    // `info`: la cache delle immagini cambia generazione dopo un'eliminazione.
    await this.act(async () => { res = all ? await api.emptyTrash() : await api.purge(ids); },
      { albums: true, info: true, local: () => this.grid.remove(gone) });
    if (res[0]) void dialog.alert(t("purge.done"), t("purge.doneMsg", { count: res[0], size: formatBytes(res[1]) }));
  }

  // Elementi della barra creati una volta sola: cambiare selezione aggiorna
  // solo testi e pulsanti, senza ricostruire tutto (e senza interrompere il
  // trascinamento del cursore dello zoom).
  private tbTitle = h("h2", { "data-tauri-drag-region": "" });
  private tbCount = h("span", { class: "muted" });
  private tbActions = h("div", { class: "tb-actions" });
  private tbKey = "";
  private searchInput = h("input", { type: "search", class: "search-input", placeholder: t("search.placeholder"), spellcheck: false });
  private searchTimer = 0;
  /** Vista da cui si è partiti a cercare: ci si torna svuotando il campo. */
  private beforeSearch: View | null = null;
  private zoomInput = h("input", { type: "range", min: String(MIN_THUMB), max: String(MAX_THUMB), class: "zoom", title: t("tb.zoom") });

  /** Ascoltatori della barra: una volta sola (la barra si ricostruisce dopo il cambio di libreria). */
  private bindToolbar() {
    this.zoomInput.addEventListener("input", () => this.grid.setSize(parseFloat(this.zoomInput.value)));
    this.searchInput.addEventListener("input", () => {
      clearTimeout(this.searchTimer);
      this.searchTimer = window.setTimeout(() => this.search(this.searchInput.value), 220);
    });
    this.searchInput.addEventListener("keydown", (e) => {
      if (e.key === "Escape") { this.searchInput.value = ""; this.search(""); this.grid.el.focus(); }
      else if (e.key === "Enter") { clearTimeout(this.searchTimer); this.search(this.searchInput.value); }
    });
    // Cmd/Ctrl+F porta alla ricerca.
    document.addEventListener("keydown", (e) => {
      if ((e.metaKey || e.ctrlKey) && keyCode(e) === "KeyF" && !this.viewer.isOpen && !document.querySelector(".dlg-back")) {
        e.preventDefault(); this.searchInput.focus(); this.searchInput.select();
      }
    });
  }

  private buildToolbar() {
    this.tbKey = "";
    this.toolbar.replaceChildren(
      h("div", { class: "tb-title", "data-tauri-drag-region": "" }, this.tbTitle, this.tbCount),
      h("label", { class: "search" }, icon("search", 15), this.searchInput),
      this.zoomInput,
      this.tbActions,
    );
  }

  private search(q: string) {
    const query = q.trim();
    if (!query) {
      if (this.view.kind === "search") void this.go(this.beforeSearch ?? { kind: "filter", filter: "all" });
      this.beforeSearch = null;
      return;
    }
    if (this.view.kind !== "search") this.beforeSearch = this.view;
    void this.go({ kind: "search", query });
  }

  renderToolbar() {
    if (!this.info) return; // schermata iniziale o libreria non raggiungibile
    if (!this.toolbar.contains(this.tbTitle)) this.buildToolbar();
    const n = this.grid.selection.size;
    const isMap = this.view.kind === "map" || this.view.kind === "people";
    const importing = this.jobs.has("import");
    const persons = this.people.persons.length;
    this.tbTitle.textContent = this.viewTitle();
    this.tbCount.textContent = this.view.kind === "people" ? (persons ? t("tb.people", { count: persons }) : "") : isMap ? "" : n ? t("tb.selected", { count: n }) : t("common.items", { count: this.grid.length });
    this.zoomInput.hidden = isMap;
    if (document.activeElement !== this.zoomInput) this.zoomInput.value = String(this.grid.targetSize);
    const person = this.view.kind === "person" ? this.view.id : null;
    const key = `${isMap}|${n > 0}|${this.inTrash}|${importing}|${this.grid.length > 0}|${person}`;
    if (key === this.tbKey) return;
    this.tbKey = key;
    this.tbActions.replaceChildren();
    if (n && !isMap) {
      this.tbActions.append(
        h("button", { class: "btn", onclick: (e: MouseEvent) => { e.stopPropagation(); this.albumPicker(e, this.sel()); } }, t("tb.addToAlbum")),
        h("button", { class: "icon-btn", title: t("fav.add"), onclick: () => this.favorite(true) }, icon("heart")),
        ...(this.inTrash
          ? [h("button", { class: "btn", onclick: () => this.trashSel(true) }, t("common.restore")),
             h("button", { class: "btn danger", onclick: () => this.purge(false) }, t("purge.ok"))]
          : [h("button", { class: "icon-btn", title: t("common.delete"), onclick: () => this.trashSel(false) }, icon("trash"))]),
      );
    } else if (this.inTrash && this.grid.length) {
      this.tbActions.append(h("button", { class: "btn danger", onclick: () => this.purge(true) }, t("tb.emptyTrash")));
    }
    if (person !== null && !n) {
      this.tbActions.append(h("button", { class: "btn", onclick: (e: MouseEvent) => {
        e.stopPropagation();
        const p = this.people.persons.find((x) => x.id === person);
        if (p) this.people.menu(e, p);
      } }, t("tb.person")));
    }
    this.tbActions.append(
      h("button", { class: "btn primary", disabled: importing, onclick: (e: MouseEvent) => { e.stopPropagation(); void this.importMenu(e); } }, icon("import", 16), importing ? t("tb.importing") : t("common.import")),
    );
  }

  // ---------- Menu ----------

  private themeMenu(e: MouseEvent) {
    menu(e, THEMES.map((th): MenuEntry =>
      [`${loadTheme() === th ? "✓ " : "   "}${themeLabel(th)}`, () => { applyTheme(th); this.renderSidebarFooter(); }]));
  }

  private async importMenu(e: MouseEvent) {
    const def = await this.appleLibrary();
    const entries: MenuEntry[] = [[t("imp.folder"), () => this.importFolder()], "-"];
    if (def) entries.push([t("imp.appleNamed", { name: def.split(/[\\/]/).pop() ?? def }), () => this.importApple(def)]);
    entries.push([def ? t("imp.appleOther") : t("imp.apple"), () => this.importApple(undefined, true)]);
    entries.push("-", [t("menu.verify"), () => this.verifyLibrary()], [t("menu.exportLibrary"), () => this.exportLibrary()],
      [t("menu.backups"), () => this.backupsDialog()], [t("menu.updates"), () => this.checkUpdates(true)]);
    menu(e, entries);
  }

  /**
   * Data e ora: per un solo elemento si sceglie il valore, per più elementi
   * si spostano tutti della stessa quantità (es. fotocamera con l'ora sbagliata).
   */
  private async editDate(ids: number[]) {
    if (!ids.length) return;
    if (ids.length === 1) {
      let current: number;
      try { current = (await api.asset(ids[0])).taken_at; } catch (e) { return dialog.alert(t("common.opFailed"), String(e)); }
      const ts = await askDate(current);
      // La data cambia l'ordine: si ricarica la vista.
      if (ts !== null) await this.act(() => api.setTakenAt(ids, ts));
      return;
    }
    const shift = await askShift(ids.length);
    if (shift !== null) await this.act(() => api.setTakenAt(ids, null, shift));
  }

  /** Backup del catalogo: elenco, backup immediato, ripristino. */
  private async backupsDialog(): Promise<void> {
    const list = await api.backups().catch(() => []);
    const label = (n: string) => {
      const m = n.match(/^library-(\d{4})(\d{2})(\d{2})-(\d{2})(\d{2})\d{2}-(.+)\.db$/);
      if (!m) return n;
      // I suffissi dei nomi dei file sono fissi (scritti dal backend in italiano).
      // "giornaliero" non si crea più, ma i vecchi backup restano in elenco.
      const kind: Record<string, Key> = { "prima-dell-import": "backup.beforeImport", giornaliero: "backup.daily", manuale: "backup.manual", "prima-del-ripristino": "backup.beforeRestore", danneggiato: "backup.corrupt" };
      const why = kind[m[6]] ? t(kind[m[6]]) : m[6].startsWith("prima-della-v") ? t("backup.beforeUpdate", { version: m[6].slice(10) }) : m[6];
      return `${fmtShortDate(Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5]) / 1000)} — ${why}`;
    };
    const action = await dialog.custom<{ restore: string } | "now" | null>((close) => ({
      title: t("backup.title"),
      message: t("backup.intro"),
      cls: "wide",
      body: [h("div", { class: "backup-list" }, ...(list.length
        ? list.map((b) => h("div", { class: "backup-row" },
            h("span", {}, label(b.name)), h("span", { class: "muted" }, formatBytes(b.size)),
            h("button", { class: "btn", onclick: () => close({ restore: b.name }) }, t("backup.restore"))))
        : [h("p", { class: "muted" }, t("backup.none"))]))],
      buttons: [{ label: t("backup.now"), value: "now" }, { label: t("common.close"), value: null, primary: true }],
      cancel: null,
    }));
    if (action === "now") {
      try { await api.backupNow(); } catch (e) { await dialog.alert(t("backup.failed"), String(e)); }
      return this.backupsDialog();
    }
    if (!action) return;
    const name = action.restore;
    if (!(await dialog.confirm(t("backup.restoreQ"), t("backup.restoreMsg", { label: label(name) }), t("backup.restore"), true))) return this.backupsDialog();
    if (!this.jobs.canStart("any")) return;
    try {
      this.info = await api.restoreBackup(name);
      await this.loadAlbums();
      await this.go({ kind: "filter", filter: "all" });
      void dialog.alert(t("backup.restored"), t("backup.restoredMsg"));
    } catch (e) { void dialog.alert(t("backup.restoreFailed"), String(e)); }
  }

  /**
   * Verifica della libreria: ricontrolla ogni originale e rigenera anteprime
   * e miniature. Gira in sottofondo: l'app resta utilizzabile.
   */
  private async verifyLibrary() {
    if (!this.jobs.canStart("rebuild")) return;
    if (!(await dialog.confirm(t("rebuild.q"), t("rebuild.msg"), t("rebuild.ok")))) return;
    const r = await this.jobs.run("rebuild", {
      label: t("verify.running"),
      cancel: api.cancelRebuild,
      listen: (panel) => api.onRebuildProgress((p) =>
        panel.set(p.done, p.total, t(p.phase === "verify" ? "rebuild.verify" : "rebuild.caches", { done: p.done, total: p.total }))),
      run: api.rebuildLibrary,
      failed: "verify.failed",
    });
    // Anteprime e miniature rigenerate: la cache delle immagini va rinnovata.
    await this.reloadInfo();
    if (!r) return;
    const { bad } = r.value;
    if (bad.length) {
      await dialog.alert(t("verify.badTitle"), t("verify.badMsg", { count: bad.length, ...fmtList(bad) }));
    } else {
      await dialog.alert(r.stopped ? t("common.stopped") : t("verify.okTitle"), r.stopped ? t("rebuild.stopped") : t("rebuild.okMsg"));
    }
    if (!r.stopped) {
      try {
        const [orphans, orphanBytes] = await api.orphans();
        if (orphans) await this.handleOrphans(orphans, orphanBytes);
      } catch (e) { void dialog.alert(t("verify.failed"), String(e)); }
    }
  }

  /** Originali presenti su disco ma non nel catalogo: recuperarli o eliminarli. */
  private async handleOrphans(n: number, bytes: number) {
    const choice = await dialog.choose(
      t("orphans.title", { count: n }),
      t("orphans.msg", { count: n, size: formatBytes(bytes) }),
      [{ label: t("common.delete"), danger: true }, { label: t("orphans.leave") }, { label: t("orphans.recover"), primary: true }]);
    if (choice === 2) {
      const res = await this.runImport(() => api.recoverOrphans());
      if (res) {
        let msg = t("orphans.recoveredMsg", { count: res.imported });
        if (res.unrecognized) msg += `\n\n${t("orphans.unrecognized", { count: res.unrecognized })}`;
        void dialog.alert(t("orphans.recovered"), msg);
      }
    } else if (choice === 0) {
      if (!(await dialog.confirm(t("orphans.deleteQ", { count: n }), t("orphans.deleteMsg"), t("common.delete"), true))) return;
      try {
        const [k, b] = await api.deleteOrphans();
        void dialog.alert(t("orphans.cleaned"), t("orphans.cleanedMsg", { count: k, size: formatBytes(b) }));
        await this.act(async () => {}, { info: true });
      } catch (e) { void dialog.alert(t("orphans.cleanFailed"), String(e)); }
    }
  }

  /** Fa scegliere una libreria .photoslibrary ovunque (anche su un disco esterno). */
  private async pickAppleLibrary(): Promise<string | null> {
    const mac = navigator.userAgent.includes("Mac");
    // Su macOS la libreria è un "pacchetto": si sceglie come un file.
    const sel = mac
      ? await open({ title: t("apple.pickTitle"), filters: [{ name: t("apple.filterName"), extensions: ["photoslibrary"] }] })
      : await open({ directory: true, title: t("apple.pickTitleDir") });
    return typeof sel === "string" ? sel : null;
  }

  private albumPicker(e: MouseEvent, ids: number[]) {
    const add = (id: number) => this.act(() => api.addToAlbum(id, ids), { albums: true, refresh: false });
    const entries: MenuEntry[] = this.albums.filter((a) => !a.is_folder).map((a): MenuEntry => [a.name, () => add(a.id)]);
    if (entries.length) entries.push("-");
    entries.push([t("album.new"), async () => { const id = await this.newAlbum(); if (id) await add(id); }]);
    menu(e, entries);
  }

  private contextMenu(e: MouseEvent, index: number) {
    const sel = this.sel();
    const v = this.view;
    const entries: MenuEntry[] = [
      // Apre l'elemento cliccato, non il primo della selezione.
      [t("ctx.open"), () => this.openViewer(index)],
      [t("ctx.addToAlbum"), () => this.albumPicker(e, sel)],
    ];
    if (v.kind === "album") {
      const clicked = this.grid.ids()[index];
      entries.push([t("ctx.removeFromAlbum"), () => this.act(() => api.removeFromAlbum(v.id, sel), { albums: true, local: () => this.grid.remove(sel) })]);
      entries.push([t("ctx.setCover"), () => this.act(() => api.setAlbumCover(v.id, clicked), { albums: true, refresh: false })]);
      const chosen = new Set(sel);
      entries.push([t("ctx.moveToStart"), () => this.act(() => api.reorderAlbum(v.id, sel, this.grid.ids().find((x) => !chosen.has(x)) ?? null), { albums: true })]);
      entries.push([t("ctx.moveToEnd"), () => this.act(() => api.reorderAlbum(v.id, sel, null), { albums: true })]);
    }
    if (v.kind === "person") {
      const who = this.people.nameOf(v.id);
      entries.push([who ? t("ctx.notPerson", { name: who }) : t("ctx.notThisPerson"), () => this.act(async () => {
        await api.removeFromPerson(v.id, sel);
        await this.people.reload();
      }, { local: () => this.grid.remove(sel) })]);
    }
    entries.push(
      "-",
      v.kind === "filter" && v.filter === "hidden" ? [t("ctx.unhide"), () => this.hide(false)] : [t("ctx.hide"), () => this.hide(true)],
      [t("ctx.editDate"), () => this.editDate(sel)],
      v.kind === "filter" && v.filter === "screenshots"
        ? [t("ctx.notScreenshot"), () => this.act(() => api.setScreenshot(sel, false), { local: () => this.grid.remove(sel) })]
        : [t("ctx.markScreenshot"), () => this.act(() => api.setScreenshot(sel, true), { refresh: false })],
      [t("ctx.export"), () => this.exportSel(sel)],
      "-",
      ...(this.inTrash
        ? [[t("common.restore"), () => this.trashSel(true)], [t("ctx.purge"), () => this.purge(false)]] as MenuEntry[]
        : [[t("common.delete"), () => this.trashSel(false)]] as MenuEntry[]),
    );
    menu(e, entries);
  }

  private albumMenu(e: MouseEvent, a: Album) {
    // Cartelle in cui si può spostare: non se stessa né le sue sottocartelle.
    const inside = this.subtree(a.id);
    const targets = this.albums.filter((x) => x.is_folder && !inside.has(x.id) && x.id !== a.parent_id);
    const entries: MenuEntry[] = [];
    if (a.is_folder) entries.push([t("album.newHere"), () => this.newAlbum(a.id)], [t("album.newFolderHere"), () => this.newAlbum(a.id, true)], "-");
    if (!a.is_folder) {
      const sorts: [AlbumSort, string][] = [["newest", t("album.sortNewest")], ["oldest", t("album.sortOldest")], ["manual", t("album.sortManual")]];
      for (const [k, label] of sorts) {
        const viewing = this.view.kind === "album" && this.view.id === a.id;
        entries.push([`${a.sort === k ? "✓ " : ""}${label}`, () => this.act(() => api.setAlbumSort(a.id, k), { albums: true, refresh: viewing })]);
      }
      entries.push("-");
    }
    entries.push([t("common.rename"), async () => {
      const n = (await dialog.prompt(a.is_folder ? t("album.renameFolderTitle") : t("album.renameAlbumTitle"), a.name, { ok: t("album.renameOk") }))?.trim();
      if (n) await this.act(() => api.renameAlbum(a.id, n), { albums: true, refresh: false });
    }]);
    if (a.parent_id !== null) entries.push([t("album.moveTop"), () => this.act(() => api.moveAlbum(a.id, null), { albums: true, refresh: false })]);
    for (const tg of targets) entries.push([t("album.moveInto", { name: tg.name }), () => this.act(() => api.moveAlbum(a.id, tg.id), { albums: true, refresh: false })]);
    entries.push("-", [a.is_folder ? t("album.deleteFolder") : t("album.deleteAlbum"), async () => {
      const msg = a.is_folder ? t("album.deleteFolderMsg") : t("album.deleteAlbumMsg");
      const q = a.is_folder ? t("album.deleteFolderQ", { name: a.name }) : t("album.deleteAlbumQ", { name: a.name });
      if (!(await dialog.confirm(q, msg, t("common.delete"), true))) return;
      const viewing = this.view.kind === "album" && this.view.id === a.id;
      await this.act(() => api.deleteAlbum(a.id), { albums: true, refresh: false });
      if (viewing) await this.go({ kind: "filter", filter: "all" });
    }]);
    menu(e, entries);
  }

  private async newAlbum(parent: number | null = null, folder = false): Promise<number | null> {
    const name = (await dialog.prompt(folder ? t("album.newFolderTitle") : t("album.newAlbumTitle"), "", { placeholder: folder ? t("album.folderPlaceholder") : t("album.albumPlaceholder"), ok: t("common.create") }))?.trim();
    if (!name) return null;
    try {
      const id = await api.createAlbum(name, parent, folder);
      await this.loadAlbums();
      return id;
    } catch (e) {
      void dialog.alert(t("album.createFailed"), String(e));
      return null;
    }
  }

  // ---------- Export ----------

  private exportOpts: ExportOptions = (() => {
    const def: ExportOptions = { format: "original", apply_edits: false, quality: 92, max_side: null, folders: "flat", xmp: false, set_mtime: true, live_video: true };
    try { return { ...def, ...JSON.parse(getPref("exportOptions") ?? "{}") }; } catch { return def; }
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
    const editsRow = check(t("export.applyEdits"), o.apply_edits, (v) => (o.apply_edits = v));
    const qualityRow = h("label", { class: "field" }, t("export.quality"), h("div", { class: "row" }, quality, qVal));
    const sizeRow = h("label", { class: "field" }, t("export.size"),
      sel(String(o.max_side ?? 0), [["0", t("export.sizeOrig")], ...["4096", "2048", "1080"].map((px): [string, string] => [px, t("export.sizeLong", { px })])], (v) => (o.max_side = +v || null)));
    const update = () => {
      editsRow.hidden = o.format !== "original";
      qualityRow.hidden = o.format !== "jpeg";
      sizeRow.hidden = o.format === "original";
    };
    update();
    const ok = await dialog.custom<boolean>({
      title: t("export.title", { count: ids.length }),
      body: [
        h("label", { class: "field" }, t("export.format"), sel(o.format, [["original", t("export.formatOrig")], ["jpeg", "JPEG"], ["png", "PNG"]], (v) => (o.format = v))),
        editsRow, qualityRow, sizeRow,
        h("label", { class: "field" }, t("export.folders"), sel(o.folders, [["flat", t("export.foldersNone")], ["date", t("export.foldersDate")], ["album", t("export.foldersAlbum")]], (v) => (o.folders = v))),
        check(t("export.xmp"), o.xmp, (v) => (o.xmp = v)),
        check(t("export.mtime"), o.set_mtime, (v) => (o.set_mtime = v)),
        check(t("export.live"), o.live_video, (v) => (o.live_video = v)),
      ],
      buttons: [{ label: t("common.cancel"), value: false }, { label: t("export.ok"), value: true, primary: true }],
      cancel: false,
      enter: () => true,
    });
    if (!ok) return;
    this.exportOpts = o;
    setPref("exportOptions", JSON.stringify(o));
    const dir = await open({ directory: true, title: t("export.pickDir") });
    if (typeof dir !== "string") return;
    await this.runExport(() => api.export(ids, dir, o));
  }

  /** Tutta la libreria: originali, cartelle per data, .xmp e video delle Live Photo. */
  private async exportLibrary() {
    if (!this.info || !this.jobs.canStart("export")) return;
    const dir = await open({ directory: true, title: t("exportLib.pickDir") });
    if (typeof dir !== "string") return;
    const info = await api.libraryInfo().catch(() => this.info);
    if (!info) return;
    this.setInfo(info);
    const s = info.stats;
    const ok = await dialog.confirm(t("exportLib.q"),
      t("exportLib.msg", { count: s.assets, size: formatBytes(s.orig_bytes), dir }), t("exportLib.ok"));
    if (ok) await this.runExport(() => api.exportLibrary(dir));
  }

  /** Avanzamento dell'export (Stop compreso) e riepilogo finale. */
  private async runExport(fn: () => Promise<ExportProgress>) {
    const res = await this.jobs.run("export", {
      label: t("export.running"),
      cancel: api.cancelExport,
      listen: (panel) => api.onExportProgress((p) => panel.set(p.done, p.total, t("export.progress", { done: p.done, total: p.total }))),
      run: fn,
      failed: "export.failed",
    });
    if (!res) return;
    const r = res.value;
    const ok = r.done - r.errors.length;
    const head = r.cancelled ? t("export.cancelledHead", { count: ok }) : t("export.doneHead", { count: ok });
    if (r.errors.length) {
      void dialog.alert(t("export.withErrors"), t("export.errorsMsg", { head, count: r.errors.length, ...fmtList(r.errors) }));
    } else {
      void dialog.alert(r.cancelled ? t("export.cancelled") : t("export.done"), head);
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
    }).catch(noop);
  }

  private async importFolder() {
    const dir = await open({ directory: true, title: t("import.pickDir") });
    if (typeof dir === "string") await this.runImport(() => api.importFolder(dir));
  }

  private async importApple(path?: string, choose = false) {
    let p = path ?? (choose ? null : await this.appleLibrary());
    if (!p) p = await this.pickAppleLibrary();
    if (!p) return;
    const r = await this.runImport(() => api.importApple(p));
    if (r) {
      let msg = t("apple.summary", { albums: r.albums, live: r.live_photos, edited: r.edited });
      if (r.missing_originals) msg += `\n\n${t("apple.missing", { count: r.missing_originals })}`;
      void dialog.alert(t("apple.done"), msg);
    }
  }

  /** Dopo un import: interruzione, foto tornate dal cestino, file non verificati, errori. */
  private async afterImport(res: Progress | { progress: Progress }) {
    const p = "progress" in res ? res.progress : res;
    const msgs = [p.cancelled ? t("import.stopped", { count: p.imported }) : "", p.restored ? t("import.restored", { count: p.restored }) : ""];
    if (msgs.some(Boolean)) notice(msgs.filter(Boolean).join(" "));
    const bad = p.unverified ?? [];
    if (bad.length) {
      await dialog.alert(t("import.unverifiedTitle", { count: bad.length }),
        t("import.unverifiedMsg", { count: bad.length, ...fmtList(bad) }));
    }
    await this.reportImportErrors(p);
  }

  /** Se qualche file non è stato importato, dice quali e perché. */
  private async reportImportErrors(p: Progress) {
    if (!p.failed) return;
    const { list, more } = fmtList(p.errors, 8, p.failed);
    const where = p.log_file ? `\n\n${t("importErr.where", { path: p.log_file })}` : "";
    const buttons = [{ id: "copy", label: t("importErr.copy") }, ...(p.log_file ? [{ id: "log", label: t("importErr.showLog") }] : []), { id: "ok", label: t("common.ok"), primary: true }];
    const i = await dialog.choose(t("importErr.title", { count: p.failed }), `${list}${more}${where}`, buttons);
    const choice = buttons[i]?.id;
    if (choice === "copy") {
      await navigator.clipboard.writeText(logText(p)).catch(noop);
      void dialog.alert(t("importErr.copied"), t("importErr.copiedMsg"));
    } else if (choice === "log" && p.log_file) {
      api.reveal(p.log_file).catch((e) => dialog.alert(t("importErr.revealFailed"), String(e)));
    }
  }

  private async runImport<T extends Progress | { progress: Progress }>(fn: () => Promise<T>): Promise<T | null> {
    let lastRefresh = Date.now();
    let refreshing = false;
    const r = await this.jobs.run("import", {
      label: t("import.preparing"),
      cancel: api.cancelImport,
      listen: (panel) => api.onImportProgress((p: Progress) => {
        panel.set(p.done, p.total, `${p.phase} ${p.total ? `${fmtInt(p.done)} / ${fmtInt(p.total)}` : ""}`);
        const saved = p.bytes_in ? Math.round(100 * (1 - p.bytes_stored / p.bytes_in)) : 0;
        panel.detail.textContent = [
          t("import.new", { count: p.imported }),
          t("import.dups", { count: p.duplicates }),
          p.skipped ? t("import.skipped", { count: p.skipped }) : "",
          t("import.errors", { count: p.failed }),
          `${formatBytes(p.bytes_in)} → ${formatBytes(p.bytes_stored)}${saved > 0 ? ` (−${saved}%)` : ""}`,
        ].filter(Boolean).join(" · ");
        // Aggiorna la griglia ogni tanto durante l'import: mai mentre si
        // scorre, e meno spesso quanto più è grande la libreria.
        const k = this.view.kind;
        if (!refreshing && k !== "map" && k !== "people" && !this.viewer.isOpen && !this.grid.busy
            && Date.now() - lastRefresh > importRefreshMs(this.grid.length)) {
          refreshing = true;
          this.refresh(true).finally(() => { refreshing = false; lastRefresh = Date.now(); });
        }
      }),
      run: fn,
      failed: "import.failed",
    });
    if (r) void this.afterImport(r.value);
    await this.loadAlbums().catch(noop);
    await this.refresh(true);
    return r?.value ?? null;
  }
}

// La lingua va caricata prima di costruire l'interfaccia.
initLang().finally(() => new App().start());

/** Testo da copiare: gli errori (tutti quelli mostrati) con un riepilogo. */
function logText(p: Progress): string {
  const tail = p.failed > p.errors.length ? `\n${t("importErr.fullListIn", { path: p.log_file ?? "" })}` : "";
  return `PhotoApp — ${t("importErr.title", { count: p.failed })}\n${p.errors.join("\n")}${tail}`;
}
