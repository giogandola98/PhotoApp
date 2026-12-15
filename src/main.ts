import { open } from "@tauri-apps/plugin-dialog";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { api, h, media, formatBytes, fmtInt, fmtShortDate, fmtList, keyCode, type Album, type BackupInfo, type FilterName, type GridData, type LibraryInfo, type OfflineLibrary, type Progress, type ExportOptions, type ExportProgress, type AlbumSort } from "./api";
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
import { errorCode, errorText, stripCode } from "./errors";
import { sameView, navKey, type View } from "./view";
import { backupDialog, progressLine, restoreWizard, setRestoreOpener, staleLine } from "./backup";
// The map (MapLibre, ~1 MB) is loaded only when needed.
import type { PhotoMap } from "./map";

applyTheme(loadTheme());

/** How often to refresh the grid during an import (ms): more often with few photos. */
const importRefreshMs = (items: number) => Math.min(30000, 4000 + items * 0.05);
/** How long the map can stay out of view before it is freed (WebGL and tiles in memory). */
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

/** Options of `act()`: what to update after a successful action. */
interface ActOpts {
  /** Reloads the albums (names, counts). */
  albums?: boolean;
  /** Reloads the library info right away (the image cache may have changed). */
  info?: boolean;
  /** In-place update of the grid, instead of reloading the view. */
  local?: () => void;
  /** `false`: the view does not change (e.g. adding to an album). */
  refresh?: boolean;
}

/** Folder + name, with the separator of the chosen path (Windows too). */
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
  /** Face analysis progress, shown at the bottom of the sidebar. */
  private facesLine = "";
  /** Progress of the running backup, for the sidebar. */
  private backupLine = "";
  /** Backup too old: warning in the sidebar. */
  private backupWarn = "";
  /** Reloads the backup state (set in `start`). */
  private refreshBackup: () => void = () => {};
  /** Library for which the backup state was read. */
  private backupFor: string | null = null;
  private appleP?: Promise<string | null>;

  async start() {
    this.root.append(h("div", { class: "shell" }, this.sidebar, h("div", { class: "main" }, this.toolbar, this.content)), this.viewer.el);
    document.body.append(this.jobs.panels);
    this.jobs.onChange = () => this.renderToolbar();
    this.grid.onOpen = (i) => this.openViewer(i);
    this.grid.onSelect = () => this.renderToolbar();
    this.grid.onContext = (e, i) => this.contextMenu(e, i);
    // The cell's heart is already updated: just save.
    this.grid.onFavorite = (id, v) => this.favoriteIds([id], v, true);
    this.viewer.peek = (id) => this.grid.peek(id);
    this.viewer.onClose = (changes) => { void this.afterViewer(changes); this.grid.el.focus(); };
    this.viewer.onShowOnMap = async (lat, lon) => { await this.go({ kind: "map" }); (await this.getMap()).flyTo(lat, lon); };
    this.bindToolbar();
    this.buildToolbar();
    this.setupDragDrop();
    setRestoreOpener((path) => void this.openRestored(path));
    // Native menu bar items: ids defined in src-tauri/src/menu.rs
    // (a test there checks that each one has its handler here).
    const MENU_ACTIONS: Record<string, () => unknown> = {
      "verify": () => this.verifyLibrary(),
      "catalog-backups": () => this.backupsDialog(),
      "export-library": () => this.exportLibrary(),
      "find-orphans": () => this.findOrphans(),
      "check-updates": () => this.checkUpdates(true),
      "backup-settings": () => backupDialog(),
      "backup-now": () => api.backupRunNow(null).catch((e) => dialog.alert(t("common.opFailed"), errorText(e))),
      "backup-restore": async () => {
        const dests = await api.backupDestinations().catch(() => []);
        const path = await restoreWizard(dests);
        if (path) void this.openRestored(path);
      },
    };
    api.onMenuAction((id) => { if (Object.prototype.hasOwnProperty.call(MENU_ACTIONS, id)) void MENU_ACTIONS[id](); }).catch(noop);
    api.onLibraryWarning(showWarning).catch(noop);
    // Backup: progress and warning if it is too old.
    // A progress event that arrives after the run ends does not turn the line back on.
    // An event with no known run (first run before the first read) causes
    // the state to be read again. Only the latest read counts.
    let backupRunning = false;
    let backupSeq = 0;
    const backupState = () => {
      const n = ++backupSeq;
      return api.backupDestinations().then((list) => {
        if (n !== backupSeq) return;
        this.backupWarn = staleLine(list);
        backupRunning = list.some((d) => d.running);
        if (!backupRunning) this.backupLine = "";
        this.renderSidebarFooter();
      }).catch((e) => {
        if (n !== backupSeq) return;
        // No library open: nothing to say about the backup.
        // Otherwise the state is unreadable: say so, instead of hiding the warning.
        console.error("backup state", e);
        this.backupWarn = this.info ? t("bk.stateFailed") : "";
        this.renderSidebarFooter();
      });
    };
    this.refreshBackup = () => void backupState();
    api.onBackupProgress((p) => {
      if (!backupRunning) { void backupState(); return; }
      this.backupLine = progressLine(p);
      this.renderSidebarFooter();
    }).catch(noop);
    api.onBackupStatus(() => void backupState()).catch(noop);
    window.setTimeout(() => void backupState(), 3000);
    // The backup's age grows even without events (disk disconnected for
    // days): the warning is recomputed every hour.
    window.setInterval(() => void backupState(), 3600_000);
    // Quitting with an import, export or verification running: ask to confirm.
    // One question at a time: further quit requests (repeated Cmd+Q)
    // while the confirmation is open do not stack more.
    let quitAsking = false;
    api.onQuitRequested(async () => {
      if (quitAsking) return;
      quitAsking = true;
      try {
        if (await dialog.confirm(t("quit.title"), t("quit.msg"), t("quit.ok"), true)) {
          api.quitApp().catch((e) => dialog.alert(t("common.opFailed"), errorText(e)));
        }
      } finally {
        quitAsking = false;
      }
    }).catch(noop);
    // Web links open in the system browser, never in the app.
    document.addEventListener("click", (e) => {
      const a = (e.target as Element | null)?.closest?.("a[href]");
      const href = a?.getAttribute("href") ?? "";
      if (!/^https?:\/\//i.test(href)) return;
      e.preventDefault();
      api.openExternal(href).catch(noop);
    });
    // The library could not be reopened (after a failed restore or
    // update): the screen with the reason and the restore option.
    api.onLibraryOffline(async () => {
      this.info = null;
      const off = await api.offlineLibrary().catch(() => null);
      if (off) this.offline(off);
    }).catch(noop);
    api.onFacesProgress((p) => {
      if (p.phase === "scan") this.facesLine = p.total ? t("faces.progressScan", { done: p.done, total: p.total }) : "";
      else if (p.phase === "download") this.facesLine = t("faces.progressDownload", { pct: Math.min(100, Math.round((100 * p.done) / Math.max(1, p.total))) });
      else this.facesLine = "";
      if (p.phase === "error" && p.message) void dialog.alert(t("faces.title"), p.message);
      this.renderSidebarFooter();
      // People appear while the analysis progresses.
      if ((p.phase === "done" || p.phase === "scan") && this.view.kind === "people") this.people.throttled();
    }).catch(noop);
    // Update check shortly after startup, without bothering if there is no network.
    setTimeout(() => this.checkUpdates(false), 8000);
    try {
      this.info = await api.libraryInfo();
      if (!this.info) {
        const offline = await api.offlineLibrary();
        return offline ? this.offline(offline) : await this.welcome();
      }
      // Albums and grid in parallel (the stats have already arrived).
      await Promise.all([this.loadAlbums(false), this.go(this.view)]);
      this.checkWarnings();
    } catch (e) {
      void dialog.alert(t("common.loadFailed"), errorText(e));
    }
  }

  /** Path of the Apple Photos library (asked only once). */
  private appleLibrary(): Promise<string | null> {
    return (this.appleP ??= api.appleLibraryPath().catch(() => null));
  }

  /** New version on GitHub: asks whether to install it (download, install, restart). */
  private async checkUpdates(manual: boolean) {
    let up: Awaited<ReturnType<typeof api.checkUpdate>>;
    try {
      up = await api.checkUpdate();
    } catch (e) {
      if (manual) void dialog.alert(t("update.checkFailed"), errorText(e));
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
    // Installing restarts the app: not during an import, export or verification.
    if (i !== 2 || !this.jobs.canStart("any")) return;
    const label = t("update.downloading", { version: up.version });
    const panel = this.jobs.panel(label);
    const un = await api.onUpdateProgress((got, total) => {
      if (total) panel.set(got, total, label);
    });
    try {
      await api.installUpdate(up.version);
    } catch (e) {
      void dialog.alert(t("update.failed"), errorText(e));
    } finally {
      un();
      panel.el.remove();
    }
  }

  /**
   * The last library did not open. Unreachable (disk disconnected):
   * do not offer to create a new one. Cannot be opened: the real reason and
   * the option to restore a catalog backup.
   */
  private offline({ path, error, kind }: OfflineLibrary) {
    const retryBtn = h("button", { class: "btn primary" }, t("common.retry"));
    // Catalog locked by another app or from a newer version: a backup does not help.
    const canRestore = !!error && kind !== "locked" && kind !== "too_new";
    const restoreBtn = canRestore ? h("button", { class: "btn" }, t("offline.restoreBackup")) : null;
    const otherBtn = h("button", { class: "btn" }, t("offline.useOther"));
    const buttons = [retryBtn, restoreBtn, otherBtn].filter((b): b is HTMLButtonElement => !!b);
    /**
     * One call at a time: the buttons stay disabled until it
     * finishes. If we stay on this screen (action failed), keyboard
     * focus returns to "Retry".
     */
    const busy = async (fn: () => Promise<void>) => {
      if (retryBtn.disabled) return;
      for (const b of buttons) b.disabled = true;
      try { await fn(); } finally {
        for (const b of buttons) b.disabled = false;
        if (retryBtn.isConnected) retryBtn.focus();
      }
    };
    retryBtn.addEventListener("click", () => busy(async () => {
      // Only opening counts as "does not open": later errors have their own message.
      try {
        this.info = await api.openLibrary(path, false);
      } catch (e) {
        // The backend remembered the reason (catalog damaged, in use…): the
        // screen is redrawn with this attempt's error and, if
        // needed, the restore (the kind comes from the backend state).
        const now = await api.offlineLibrary().catch(() => null);
        if (now?.error) { this.offline({ ...now, error: errorText(e) }); return; }
        if (error) void dialog.alert(t("offline.openFailedTitle"), errorText(e));
        else void dialog.alert(t("offline.retryFailed"), t("offline.retryFailedMsg", { path }));
        return;
      }
      await this.showLibrary();
    }));
    restoreBtn?.addEventListener("click", () => busy(() => this.restoreOffline(path)));
    otherBtn.addEventListener("click", () => busy(() => this.welcome()));
    this.sidebar.replaceChildren();
    this.toolbar.replaceChildren();
    this.content.replaceChildren(
      h("div", { class: "welcome" },
        h("img", { src: "/icon.svg", class: "welcome-icon", alt: "" }),
        h("h1", {}, t(error ? "offline.openFailedTitle" : "offline.title")),
        h("p", {}, t(error ? "offline.openFailedMsg" : "offline.msg")),
        error ? h("p", { class: "error-text", role: "alert" }, error) : null,
        h("p", { class: "muted" }, path),
        h("div", { class: "row" }, ...buttons),
      ),
    );
    // Keyboard and screen readers start from the main action.
    retryBtn.focus();
  }

  /** After opening or restoring a library: albums and grid (an error here is not a failed open). */
  private async showLibrary() {
    try {
      await this.loadAlbums();
      await this.go({ kind: "filter", filter: "all" });
    } catch (e) {
      void dialog.alert(t("common.loadFailed"), errorText(e));
    }
    this.checkWarnings();
  }

  /** Warnings about the open library (file system without locks, failing backups): in a box, non-blocking. */
  private checkWarnings() {
    api.libraryWarnings().then((list) => list.forEach(showWarning)).catch(noop);
  }

  /** Restore of a catalog backup of a library that does not open. */
  private async restoreOffline(path: string) {
    let list: BackupInfo[];
    try { list = await api.libraryBackups(path); } catch (e) { void dialog.alert(t("backup.restoreFailed"), errorText(e)); return; }
    if (!list.length) { void dialog.alert(t("backup.title"), t("offline.noBackups")); return; }
    const name = await dialog.custom<string | null>((close) => ({
      title: t("backup.title"),
      message: t("offline.pickBackup"),
      cls: "wide",
      body: [backupList(list, (n) => close(n))],
      buttons: [{ label: t("common.cancel"), value: null }],
      cancel: null,
    }));
    if (!name) return;
    if (!(await dialog.confirm(t("backup.restoreQ"), t("backup.restoreMsg", { label: backupLabel(name) }), t("backup.restore"), true))) return;
    try {
      this.info = await api.restoreLibraryBackup(path, name);
    } catch (e) { void dialog.alert(t("backup.restoreFailed"), errorText(e)); return; }
    await this.showLibrary();
    void dialog.alert(t("backup.restored"), t("backup.restoredMsg"));
  }

  /** Opens the just-restored library in place of the open one. */
  private async openRestored(path: string) {
    // A running import, export or verification works on the open library.
    if (!this.jobs.canStart("any")) return;
    try {
      this.info = await api.openLibrary(path, false);
      this.grid.clearSelection();
      await this.loadAlbums();
      await this.go({ kind: "filter", filter: "all" });
    } catch (e) {
      void dialog.alert(t("welcome.openFailed"), errorText(e));
      return;
    }
    this.checkWarnings();
  }

  // ---------- Welcome screen ----------

  /** First launch, or `switching`: switching away from the open library. */
  private async welcome(switching = false) {
    const def = await api.defaultLibraryPath().catch(() => "");
    const apple = switching ? null : await this.appleLibrary();
    const pathInput = h("input", { class: "path-input", value: def, spellcheck: false });
    const create = async (mustExist = false) => {
      // A running import, export or verification works on the open library.
      if (switching && !this.jobs.canStart("any")) return;
      try {
        this.info = await api.openLibrary(pathInput.value, !mustExist);
        this.grid.clearSelection();
        await this.loadAlbums();
        await this.go({ kind: "filter", filter: "all" });
      } catch (e) {
        void dialog.alert(t("welcome.openFailed"), errorText(e));
        return;
      }
      this.checkWarnings();
      if (apple && await dialog.confirm(t("welcome.importAppleQ"), t("welcome.importAppleMsg"), t("common.import"))) void this.importApple(apple);
    };
    const back = this.view;
    if (!switching) this.sidebar.replaceChildren();
    this.toolbar.replaceChildren();
    this.content.replaceChildren(
      h("div", { class: "welcome" },
        h("img", { src: "/icon.svg", class: "welcome-icon", alt: "" }),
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
          h("button", { class: "btn", onclick: async () => {
            const path = await restoreWizard();
            if (path) { pathInput.value = path; void create(true); }
          } }, t("rs.button")),
          switching ? h("button", { class: "btn", onclick: () => { this.renderSidebar(); void this.go(back); } }, t("common.cancel")) : null),
      ),
    );
  }

  // ---------- Navigation ----------

  private getMap(): Promise<PhotoMap> {
    this.mapP ??= import("./map").then(({ PhotoMap }) => {
      const m = new PhotoMap();
      m.onOpenIds = (ids, title) => this.go({ kind: "ids", ids, title });
      return m;
    });
    return this.mapP;
  }

  private albumsKey = "";
  /** Reloads the albums; the sidebar is rebuilt only if they changed. */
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
  /** New library info: stats and, if the cache changed, images. */
  private setInfo(i: LibraryInfo | null) {
    this.info = i;
    // Another library (or the first one opened): its own backup state, not
    // the previous one's.
    const path = i?.path ?? null;
    if (path !== this.backupFor) {
      this.backupFor = path;
      this.backupWarn = "";
      this.backupLine = "";
      this.refreshBackup();
    }
    this.renderSidebarFooter();
    // api.libraryInfo() has already updated the image token: the grid requests them again.
    if (this.epochSeen !== -1 && this.epochSeen !== media.epoch) this.grid.render();
    this.epochSeen = media.epoch;
  }

  /** Reloads the info right away (after deletions, restores, verification). */
  private async reloadInfo() {
    try { this.setInfo(await api.libraryInfo()); } catch { /* the previous ones stay */ }
  }

  private statsTimer = 0;
  /** Sidebar stats: a single read after a burst of actions. */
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
      if (this.view === v) void dialog.alert(t("common.loadFailed"), errorText(e));
      return;
    }
    if (this.grid.el.parentElement !== this.content || this.content.childElementCount > 1) this.content.replaceChildren(this.grid.el);
    await this.refresh(false);
    // While typing in search the focus stays in the field.
    if (document.activeElement !== this.searchInput) this.grid.el.focus();
  }

  /** Map out of view: freed after a minute; going back to it cancels that. */
  private mapIdle(away: boolean) {
    clearTimeout(this.mapIdleTimer);
    if (!away || !this.mapP) return;
    this.mapIdleTimer = window.setTimeout(() => {
      if (this.view.kind !== "map") void this.mapP?.then((m) => m.destroy());
    }, MAP_IDLE_MS);
  }

  private refreshSeq = 0;
  /** `refreshSeq` of the view read in progress (0: none). */
  private refreshing = 0;
  private async refresh(keepScroll: boolean) {
    const view = this.view;
    try {
      if (view.kind === "map") { await (await this.getMap()).show(); return; }
      if (view.kind === "people") { await this.people.show(); return; }
    } catch (e) {
      if (this.view === view) void dialog.alert(t("common.loadFailed"), errorText(e));
      return;
    }
    // Only the most recent response counts: quick clicks or refreshes during
    // import must not show the wrong view.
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
      if (seq === this.refreshSeq && view === this.view) void dialog.alert(t("common.loadFailed"), errorText(e));
      return;
    } finally {
      if (this.refreshing === seq) this.refreshing = 0;
    }
    if (seq !== this.refreshSeq || view !== this.view) return;
    // The catalog already returns newest to oldest: new photos
    // are at the top and the view starts from the top.
    // The grid must never be detached from the DOM during a refresh: WebKit
    // resets the scroll of a removed element and the view would stay empty.
    if (this.grid.el.parentElement !== this.content) this.content.replaceChildren(this.grid.el);
    this.content.querySelector(":scope > .empty")?.remove();
    // Same look everywhere: newest at the top, grouped by month.
    // The trash is an exception because it is sorted by deletion date.
    // Album in custom order: no month headers, reorder by dragging.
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

  // ---------- Sidebar ----------

  private navItem(label: string, ic: IconName, key: string, onclick: () => void, extra?: HTMLElement) {
    const active = key === navKey(this.view);
    return h("button", { class: `nav-item${active ? " active" : ""}`, "data-nav": key, "aria-current": active ? "page" : null, onclick }, h("span", { class: "nav-icon" }, icon(ic)), h("span", { class: "nav-label" }, label), extra ?? null);
  }

  /** Highlights the active item without rebuilding the sidebar (and without losing its scroll). */
  private markActive() {
    if (!this.sidebar.querySelector(".nav-scroll")) { this.renderSidebar(); return; }
    const key = navKey(this.view);
    for (const el of this.sidebar.querySelectorAll<HTMLElement>("[data-nav]")) {
      const on = el.dataset.nav === key;
      el.classList.toggle("active", on);
      // Active item for screen readers too.
      if (on) el.setAttribute("aria-current", "page"); else el.removeAttribute("aria-current");
    }
  }

  /** The album or folder and everything it contains (where it cannot be moved). */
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
      // An album whose parent no longer exists goes to the top level.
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
        // Albums and folders are dragged into a folder; photos onto an album.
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
      // No live region: the text changes every half second during a run.
      this.backupLine ? h("div", { class: "muted" }, this.backupLine) : "",
      this.backupWarn ? h("button", { class: "link danger-text", onclick: () => void backupDialog() }, this.backupWarn) : "",
      h("div", { class: "row footer-links" },
        h("button", { class: "link", title: this.info.path, onclick: () => this.switchLibrary() }, t("footer.switchLibrary")),
        h("button", { class: "link", onclick: (e: MouseEvent) => { e.stopPropagation(); this.themeMenu(e); } }, t("footer.appearance", { theme: themeLabel(loadTheme()) }))),
    );
  }

  /** Library switch: not while an operation works on the open one. */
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

  /** For the People view: changes the current view without reloading it. */
  setView(v: View) { this.view = v; }

  /**
   * Runs an action on the library and reports errors. On success the
   * grid updates in place with `local` (without re-reading thousands of
   * items), stays as it is with `refresh: false`, otherwise the view is
   * reloaded. It is reloaded anyway if the action fails, if the view
   * changed meanwhile, or if a view read started before the action
   * would bring back removed items. Stats are updated lazily.
   */
  async act(fn: () => Promise<unknown>, opts: ActOpts = {}) {
    const view = this.view;
    let ok = true;
    try { await fn(); } catch (e) { ok = false; void dialog.alert(t("common.opFailed"), errorText(e)); }
    const stale = this.refreshing !== 0;
    if (stale) this.refreshSeq++; // its response must not be shown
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

  /** Removes items from the grid and, in the map's "place" view, from its list too. */
  private removeFromView(ids: number[]) {
    const v = this.view;
    if (v.kind === "ids") { const gone = new Set(ids); v.ids = v.ids.filter((x) => !gone.has(x)); }
    this.grid.remove(ids);
  }

  /** `painted`: the heart in the grid has already been updated. */
  private favoriteIds(ids: number[], v: boolean, painted = false) {
    if (!painted) this.grid.patch(ids, { fav: v });
    const leave = this.inFavorites && !v;
    return this.act(() => api.setFavorite(ids, v), { local: () => { if (leave) this.grid.remove(ids); } });
  }
  private favorite(v: boolean) { return this.favoriteIds(this.sel(), v); }
  /** Hide, delete or restore: in every view the items leave the grid. */
  private hide(v: boolean) {
    const s = this.sel();
    return this.act(() => api.setHidden(s, v), { albums: true, local: () => this.removeFromView(s) });
  }
  private trashSel(restore: boolean) {
    const s = this.sel();
    return this.act(() => api.trash(s, restore), { albums: true, info: restore, local: () => this.removeFromView(s) });
  }

  /** After the viewer: update only what changed. */
  private async afterViewer(changes: Map<number, Set<ChangeKind>>) {
    if (!changes.size) return;
    this.statsSoon();
    const has = (k: ChangeKind) => [...changes.values()].some((s) => s.has(k));
    if (has("trash")) void this.loadAlbums(false).catch(noop);
    // Date changed (the order may change), favorites removed in the
    // Favorites view, faces fixed in a person's view: reload.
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

  /** Permanent deletion of the selection (from the trash) or of the whole trash. */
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
    // `info`: the image cache changes generation after a deletion.
    await this.act(async () => { res = all ? await api.emptyTrash() : await api.purge(ids); },
      { albums: true, info: true, local: () => this.grid.remove(gone) });
    if (res[0]) void dialog.alert(t("purge.done"), t("purge.doneMsg", { count: res[0], size: formatBytes(res[1]) }));
  }

  // Toolbar elements created only once: changing the selection updates
  // only texts and buttons, without rebuilding everything (and without
  // interrupting a drag of the zoom slider).
  private tbTitle = h("h2", { "data-tauri-drag-region": "" });
  private tbCount = h("span", { class: "muted" });
  private tbActions = h("div", { class: "tb-actions" });
  private tbKey = "";
  private searchInput = h("input", { type: "search", class: "search-input", placeholder: t("search.placeholder"), spellcheck: false });
  private searchTimer = 0;
  /** View the search started from: clearing the field returns to it. */
  private beforeSearch: View | null = null;
  private zoomInput = h("input", { type: "range", min: String(MIN_THUMB), max: String(MAX_THUMB), class: "zoom", title: t("tb.zoom") });

  /** Toolbar listeners: only once (the toolbar is rebuilt after a library switch). */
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
    // Cmd/Ctrl+F goes to search.
    document.addEventListener("keydown", (e) => {
      if ((e.metaKey || e.ctrlKey) && keyCode(e) === "KeyF" && !this.viewer.isOpen && !dialog.isOpen()) {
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
    if (!this.info) return; // welcome screen or library unreachable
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
    menu(e, entries);
  }

  /**
   * Date and time: for a single item the value is chosen, for several items
   * they are all shifted by the same amount (e.g. camera with the wrong time).
   */
  private async editDate(ids: number[]) {
    if (!ids.length) return;
    if (ids.length === 1) {
      let current: number;
      try { current = (await api.asset(ids[0])).taken_at; } catch (e) { return dialog.alert(t("common.opFailed"), errorText(e)); }
      const ts = await askDate(current);
      // The date changes the order: reload the view.
      if (ts !== null) await this.act(() => api.setTakenAt(ids, ts));
      return;
    }
    const shift = await askShift(ids.length);
    if (shift !== null) await this.act(() => api.setTakenAt(ids, null, shift));
  }

  /**
   * Location: the same for all chosen items (e.g. a burst). The
   * map starts from the location of the first one that has one; with several
   * items it asks for confirmation, because their current location is replaced.
   * Only the catalog changes, never the originals.
   */
  private async editLocation(ids: number[]) {
    if (!ids.length) return;
    let start: [number, number] | null = null;
    // Only a starting point for the map: an item that cannot be read
    // (e.g. just deleted) does not stop the edit.
    const some = await Promise.allSettled(ids.slice(0, 20).map((id) => api.asset(id)));
    for (const r of some) {
      if (r.status === "fulfilled" && r.value.lat != null && r.value.lon != null) { start = [r.value.lat, r.value.lon]; break; }
    }
    let r: [number, number] | "remove" | null;
    try {
      const { pickLocation } = await import("./map");
      // With several items "Remove" is always there: one beyond the first 20 may have a location.
      r = await pickLocation(start?.[0] ?? null, start?.[1] ?? null, ids.length > 1 || start != null);
    } catch (e) { return dialog.alert(t("common.opFailed"), errorText(e)); }
    if (r === null) return;
    const [lat, lon] = r === "remove" ? [null, null] : r;
    if (ids.length > 1) {
      const ok = r === "remove"
        ? await dialog.confirm(t("loc.removeQ", { count: ids.length }), undefined, t("loc.remove"), true)
        : await dialog.confirm(t("loc.applyQ", { count: ids.length }), t("loc.applyMsg"), t("loc.apply"));
      if (!ok) return;
    }
    // The location does not change the view order: no reload.
    await this.act(() => api.setLocation(ids, lat, lon), { refresh: false });
  }

  /**
   * Auto enhance of several items: for each one light and color are
   * computed from its photo and replace the previous ones (crop and
   * rotation stay). Only the catalog changes; videos are skipped.
   */
  private async enhanceSel(ids: number[]) {
    if (!ids.length) return;
    // Manual light and color adjustments are replaced and cannot be
    // recovered: confirm as for an action that removes something.
    const ok = await dialog.confirm(t("auto.q", { count: ids.length }), t("auto.msg"), t("auto.ok"), true);
    if (!ok) return;
    const res = await this.jobs.run("enhance", {
      label: t("auto.running"),
      cancel: api.cancelAutoAdjust,
      listen: (panel) => api.onAutoProgress((done, total) => panel.set(done, total, t("auto.progress", { done, total }))),
      run: () => api.autoAdjustMany(ids),
      failed: "auto.failed",
    });
    // Even after an error or a Stop, those already done have new thumbnails.
    try { this.grid.update(await api.gridIds(ids)); } catch { await this.refresh(true); }
    if (!res) return;
    const r = res.value;
    const head = r.cancelled ? t("auto.stopped", { count: r.done }) : t("auto.done", { count: r.done });
    const skipped = r.skipped ? ` ${t("auto.skipped", { count: r.skipped })}` : "";
    if (r.failed) {
      void dialog.alert(t("auto.withErrors"), `${head}.${skipped}\n\n${t("auto.errorsMsg", { count: r.failed, ...fmtList(r.errors, 10, r.failed) })}`);
    } else {
      notice(`${head}.${skipped}`);
    }
  }

  /** Catalog backups: list, immediate backup, restore. */
  private async backupsDialog(): Promise<void> {
    const list = await api.backups().catch(() => []);
    const label = backupLabel;
    const action = await dialog.custom<{ restore: string } | "now" | null>((close) => ({
      title: t("backup.title"),
      message: t("backup.intro"),
      cls: "wide",
      body: [list.length ? backupList(list, (name) => close({ restore: name })) : h("p", { class: "muted" }, t("backup.none"))],
      buttons: [{ label: t("backup.now"), value: "now" }, { label: t("common.close"), value: null, primary: true }],
      cancel: null,
    }));
    if (action === "now") {
      try { await api.backupNow(); } catch (e) { await dialog.alert(t("backup.failed"), errorText(e)); }
      return this.backupsDialog();
    }
    if (!action) return;
    const name = action.restore;
    if (!(await dialog.confirm(t("backup.restoreQ"), t("backup.restoreMsg", { label: label(name) }), t("backup.restore"), true))) return this.backupsDialog();
    if (!this.jobs.canStart("any")) return;
    try {
      this.info = await api.restoreBackup(name);
    } catch (e) { void dialog.alert(t("backup.restoreFailed"), errorText(e)); return; }
    await this.showLibrary();
    void dialog.alert(t("backup.restored"), t("backup.restoredMsg"));
  }

  /**
   * Library verification: rechecks every original and, if requested,
   * regenerates previews and thumbnails. Runs in the background: the app stays
   * usable. The full log goes into the library's logs folder.
   */
  private async verifyLibrary() {
    if (!this.jobs.canStart("rebuild")) return;
    const regen = h("input", { type: "checkbox", checked: false });
    const ok = await dialog.custom<boolean>({
      title: t("rebuild.q"),
      message: t("rebuild.msg"),
      body: [h("label", { class: "check" }, regen, t("rebuild.regenerate"))],
      buttons: [{ label: t("common.cancel"), value: false }, { label: t("rebuild.ok"), value: true, primary: true }],
      cancel: false,
      enter: () => true,
    });
    if (!ok) return;
    const regenerate = regen.checked;
    const r = await this.jobs.run("rebuild", {
      label: t("verify.running"),
      cancel: api.cancelRebuild,
      listen: (panel) => api.onRebuildProgress((p) =>
        panel.set(p.done, p.total, t(p.phase === "verify" ? "rebuild.verify" : "rebuild.caches", { done: p.done, total: p.total }))),
      run: () => api.rebuildLibrary(regenerate),
      failed: "verify.failed",
    });
    // Previews and thumbnails regenerated: the image cache must be renewed.
    if (regenerate) await this.reloadInfo();
    if (!r) return;
    const { bad, bad_count, unreadable, unreadable_count, log_file, mark_error, log_error } = r.value;
    // Interrupted by Stop here or by the backend (e.g. quit): in both cases it is not complete.
    const stopped = r.stopped || r.value.cancelled;
    // Lists arrive truncated: the real total comes from the counters, the rest is in the log.
    const listOf = (items: string[], total: number) => {
      const l = fmtList(items, 10, total);
      if (total > items.length) l.more = `\n${t("verify.andMoreLog", { count: total - Math.min(10, items.length) })}`;
      return l;
    };
    const markLine = [
      mark_error ? t("verify.markFailed", { error: mark_error }) : "",
      log_error ? t("verify.logFailed", { error: log_error }) : "",
    ].filter(Boolean).join("\n\n");
    if (bad_count || unreadable_count) {
      const parts = [
        bad_count ? t("verify.badMsg", { count: bad_count, ...listOf(bad, bad_count) }) : "",
        unreadable_count ? t("verify.unreadableMsg", { count: unreadable_count, ...listOf(unreadable, unreadable_count) }) : "",
        markLine,
      ].filter(Boolean);
      await alertWithLog(t(bad_count ? "verify.badTitle" : "verify.unreadableTitle"), parts.join("\n\n"), log_file);
    } else {
      const msg = stopped ? t("rebuild.stopped") : regenerate ? t("rebuild.okMsg") : t("rebuild.okMsgVerifyOnly");
      await dialog.alert(stopped ? t("common.stopped") : t("verify.okTitle"), markLine ? `${msg}\n\n${markLine}` : msg);
    }
    if (!stopped) {
      try {
        const [orphans, orphanBytes] = await api.orphans();
        if (orphans) await this.handleOrphans(orphans, orphanBytes);
      } catch (e) { void dialog.alert(t("verify.failed"), errorText(e)); }
    }
  }

  /** Options → Find unlinked originals (without redoing the verification). */
  private async findOrphans() {
    // During an import the just-copied files are not in the catalog yet.
    if (!this.jobs.canStart("any")) return;
    let found: [number, number];
    try { found = await api.orphans(); } catch (e) { return dialog.alert(t("orphans.searchFailed"), errorText(e)); }
    if (found[0]) await this.handleOrphans(found[0], found[1]);
    else await dialog.alert(t("orphans.none"), t("orphans.noneMsg"));
  }

  /** Originals on disk but not in the catalog: recover or delete them. */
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
      } catch (e) { void dialog.alert(t("orphans.cleanFailed"), errorText(e)); }
    }
  }

  /** Lets the user pick a .photoslibrary library anywhere (even on an external disk). */
  private async pickAppleLibrary(): Promise<string | null> {
    const mac = navigator.userAgent.includes("Mac");
    // On macOS the library is a "package": it is picked like a file.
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
      // Opens the clicked item, not the first of the selection.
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
      [t("ctx.editLocation"), () => this.editLocation(sel)],
      [t("ctx.autoEnhance"), () => this.enhanceSel(sel)],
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
    // Folders it can be moved into: not itself nor its subfolders.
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
      void dialog.alert(t("album.createFailed"), errorText(e));
      return null;
    }
  }

  // ---------- Export ----------

  private exportOpts: ExportOptions = (() => {
    const def: ExportOptions = { format: "original", version: "original", quality: 92, max_side: null, folders: "flat", xmp: false, set_mtime: true, live_video: true };
    try {
      const { apply_edits, edited_copy, ...saved } = JSON.parse(getPref("exportOptions") ?? "{}") as Partial<ExportOptions> & { apply_edits?: boolean; edited_copy?: boolean };
      const o = { ...def, ...saved };
      // Options saved before 0.1.10: JPEG/PNG always carried the edits,
      // "original" only with "apply edits".
      // An unknown value (stale or hand-edited pref) would make the backend
      // reject the whole export: it is mapped like an old pref.
      if (!["original", "edited", "both"].includes(saved.version ?? "")) o.version = o.format !== "original" || (apply_edits && !edited_copy) ? "edited" : edited_copy ? "both" : "original";
      return o;
    } catch (e) { console.warn("export options reset", e); return def; }
  })();

  /** Dialog with the export options, then folder choice and progress. */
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
    const versionRow = h("label", { class: "field" }, t("export.version"),
      sel(o.version, [["original", t("export.versionOrig")], ["edited", t("export.versionEdited")], ["both", t("export.versionBoth")]], (v) => (o.version = v)));
    const qualityRow = h("label", { class: "field" }, t("export.quality"), h("div", { class: "row" }, quality, qVal));
    const sizeRow = h("label", { class: "field" }, t("export.size"),
      sel(String(o.max_side ?? 0), [["0", t("export.sizeOrig")], ...["4096", "2048", "1080"].map((px): [string, string] => [px, t("export.sizeLong", { px })])], (v) => (o.max_side = +v || null)));
    const update = () => {
      // With the original format, edited photos come out as JPEG: the
      // quality applies to them too.
      qualityRow.hidden = o.format === "png" || (o.format === "original" && o.version === "original");
      sizeRow.hidden = o.format === "original";
    };
    update();
    const ok = await dialog.custom<boolean>({
      title: t("export.title", { count: ids.length }),
      body: [
        h("label", { class: "field" }, t("export.format"), sel(o.format, [["original", t("export.formatOrig")], ["jpeg", "JPEG"], ["png", "PNG"]], (v) => (o.format = v))),
        versionRow, qualityRow, sizeRow,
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

  /** The whole library: originals, folders by date, .xmp and Live Photo videos. */
  private async exportLibrary() {
    if (!this.info || !this.jobs.canStart("export")) return;
    const dir = await open({ directory: true, title: t("exportLib.pickDir") });
    if (typeof dir !== "string") return;
    const info = await api.libraryInfo().catch(() => this.info);
    if (!info) return;
    this.setInfo(info);
    const s = info.stats;
    const edited = h("input", { type: "checkbox", checked: true });
    const ok = await dialog.custom<boolean>({
      title: t("exportLib.q"),
      message: t("exportLib.msg", { count: s.assets, size: formatBytes(s.orig_bytes), dir }),
      body: [h("label", { class: "check" }, edited, t("exportLib.edited"))],
      buttons: [{ label: t("common.cancel"), value: false }, { label: t("exportLib.ok"), value: true, primary: true }],
      cancel: false,
      enter: () => true,
    });
    if (ok) await this.runExport(() => api.exportLibrary(dir, edited.checked));
  }

  /** Export progress (Stop included) and final summary. */
  private async runExport(fn: () => Promise<ExportProgress>) {
    const res = await this.jobs.run("export", {
      label: t("export.running"),
      cancel: api.cancelExport,
      // First the file names are prepared (`done` counts the ready ones), then export runs.
      listen: (panel) => api.onExportProgress((p) => panel.set(p.done, p.total,
        p.preparing ? t("export.preparing") : t("export.progress", { done: p.done, total: p.total }))),
      run: fn,
      failed: "export.failed",
    });
    if (!res) return;
    const r = res.value;
    const ok = r.done - r.failed;
    const head = r.cancelled ? t("export.cancelledHead", { count: ok }) : t("export.doneHead", { count: ok });
    if (r.failed) {
      void dialog.alert(t("export.withErrors"), t("export.errorsMsg", { head, count: r.failed, ...fmtList(r.errors, 10, r.failed) }));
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
        else await this.runImport((force) => api.importFolder(p, force));
      }
    }).catch(noop);
  }

  private async importFolder() {
    const dir = await open({ directory: true, title: t("import.pickDir") });
    if (typeof dir === "string") await this.runImport((force) => api.importFolder(dir, force));
  }

  private async importApple(path?: string, choose = false) {
    let p = path ?? (choose ? null : await this.appleLibrary());
    if (!p) p = await this.pickAppleLibrary();
    if (!p) return;
    const r = await this.runImport((force) => api.importApple(p, force));
    if (r) {
      let msg = t("apple.summary", { albums: r.albums, live: r.live_photos, edited: r.edited });
      if (r.missing_originals) msg += `\n\n${t("apple.missing", { count: r.missing_originals })}`;
      // Photos library files with no item: never silently ignored.
      if (r.unmatched.length) {
        msg += `\n\n${t("apple.unmatched", { count: r.unmatched.length, ...fmtList(r.unmatched, 5) })}`;
        if (r.progress.log_file) msg += `\n${t("importErr.where", { path: r.progress.log_file })}`;
      }
      void dialog.alert(t("apple.done"), msg);
    }
  }

  /** After an import: interruption, photos back from the trash, unverified files, errors. */
  private async afterImport(res: Progress | { progress: Progress }) {
    const p = "progress" in res ? res.progress : res;
    const msgs = [p.cancelled ? t("import.stopped", { count: p.imported }) : "", p.restored ? t("import.restored", { count: p.restored }) : "",
      p.repaired ? t("import.repaired", { count: p.repaired }) : ""];
    if (msgs.some(Boolean)) notice(msgs.filter(Boolean).join(" "));
    // Warnings about the import as a whole (backup not made, log not written…).
    p.warnings.forEach(showWarning);
    const bad = p.unverified;
    if (bad.length) {
      await dialog.alert(t("import.unverifiedTitle", { count: bad.length }),
        t("import.unverifiedMsg", { count: bad.length, ...fmtList(bad) }));
    }
    // Unreadable folders (permissions, Full Disk Access on macOS).
    const dirs = p.unreadable_dirs;
    if (p.unreadable) {
      const { list, more } = fmtList(dirs, 5, p.unreadable);
      await alertWithLog(t("import.unreadableTitle", { count: p.unreadable }), `${list}${more}`, p.log_file);
    }
    await this.reportImportErrors(p);
  }

  /** If some files were not imported, tells which ones and why. */
  private async reportImportErrors(p: Progress) {
    if (!p.failed) return;
    const { list, more } = fmtList(p.errors, 8, p.failed);
    const choice = await alertWithLog(t("importErr.title", { count: p.failed }), `${list}${more}`, p.log_file, t("importErr.copy"));
    if (choice === "extra") {
      await navigator.clipboard.writeText(logText(p)).catch(noop);
      void dialog.alert(t("importErr.copied"), t("importErr.copiedMsg"));
    }
  }

  /**
   * Background import. `fn(force)`: with `force` the backend imports even if
   * it estimates that free space is not enough (the user is asked).
   */
  private async runImport<T extends Progress | { progress: Progress }>(fn: (force: boolean) => Promise<T>, force = false): Promise<T | null> {
    let lastRefresh = Date.now();
    /** Message of the "insufficient space" error, if that is what stopped the import. */
    let noSpace: string | null = null;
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
        // Refreshes the grid now and then during import: never while
        // scrolling, and less often the larger the library.
        const k = this.view.kind;
        if (!refreshing && k !== "map" && k !== "people" && !this.viewer.isOpen && !this.grid.busy
            && Date.now() - lastRefresh > importRefreshMs(this.grid.length)) {
          refreshing = true;
          this.refresh(true).finally(() => { refreshing = false; lastRefresh = Date.now(); });
        }
      }),
      run: () => fn(force),
      failed: "import.failed",
      errorText: (e) => {
        const raw = String(e);
        if (!force && errorCode(raw) === "no_space") { noSpace = stripCode(raw); return null; }
        return stripCode(raw);
      },
    });
    if (noSpace !== null) {
      // The estimate can be pessimistic (duplicates, space macOS frees by itself): the user decides.
      const go = await dialog.confirm(t("import.noSpaceTitle"), `${noSpace}\n\n${t("import.noSpaceNote")}`, t("import.anyway"));
      return go ? this.runImport(fn, true) : null;
    }
    if (r) void this.afterImport(r.value);
    await this.loadAlbums().catch(noop);
    await this.refresh(true);
    return r?.value ?? null;
  }
}

// The language must be loaded before building the UI.
initLang().finally(() => new App().start());

/** Start of the label of backups made before a catalog migration ("before-v6"). */
const BEFORE_UPDATE = "before-v";
/** The same, as written up to 0.1.9. */
const BEFORE_UPDATE_LEGACY = "prima-della-v";

/** Readable name of a catalog backup: date and reason. */
function backupLabel(n: string): string {
  const m = n.match(/^library-(\d{4})(\d{2})(\d{2})-(\d{2})(\d{2})\d{2}-(.+)\.db$/);
  if (!m) return n;
  // The file-name labels are fixed; up to 0.1.9 they were Italian, and
  // those backups stay listed with the same names.
  const kind: Record<string, Key> = {
    "before-import": "backup.beforeImport", auto: "backup.auto", manual: "backup.manual",
    "before-restore": "backup.beforeRestore", damaged: "backup.corrupt",
    "prima-dell-import": "backup.beforeImport", automatico: "backup.auto", giornaliero: "backup.auto",
    manuale: "backup.manual", "prima-del-ripristino": "backup.beforeRestore", danneggiato: "backup.corrupt",
  };
  const update = [BEFORE_UPDATE, BEFORE_UPDATE_LEGACY].find((p) => m[6].startsWith(p));
  const why = kind[m[6]] ? t(kind[m[6]])
    : update ? t("backup.beforeUpdate", { version: m[6].slice(update.length) }) : m[6];
  return `${fmtShortDate(Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5]) / 1000)} — ${why}`;
}

/** Backup list (a list for screen readers), with a Restore button for each. */
function backupList(list: readonly BackupInfo[], pick: (name: string) => void): HTMLElement {
  return h("ul", { class: "backup-list" }, ...list.map((b) => {
    const label = backupLabel(b.name);
    return h("li", { class: "backup-row" },
      h("span", {}, label), h("span", { class: "muted" }, formatBytes(b.size)),
      h("button", { class: "btn", "aria-label": t("backup.restoreFrom", { label }), onclick: () => pick(b.name) }, t("backup.restore")));
  }));
}


/**
 * Message with, if there is a log file, where it is and the
 * "Show log" button (which reveals it in Finder/Explorer). `extra`:
 * label of an extra button on the left. Returns the pressed button.
 */
async function alertWithLog(title: string, message: string, logFile: string | null, extra?: string): Promise<"extra" | "log" | "ok"> {
  const where = logFile ? `\n\n${t("importErr.where", { path: logFile })}` : "";
  const buttons = [
    ...(extra ? [{ label: extra, value: "extra" as const }] : []),
    ...(logFile ? [{ label: t("importErr.showLog"), value: "log" as const }] : []),
    { label: t("common.ok"), value: "ok" as const, primary: true },
  ];
  const v = await dialog.custom<"extra" | "log" | "ok">({ title, message: `${message}${where}`, buttons, cancel: "ok", cls: "wide" });
  if (v === "log" && logFile) api.reveal(logFile).catch((e) => dialog.alert(t("importErr.revealFailed"), errorText(e)));
  return v;
}

/** Warnings already shown in this session (even if closed): each only once. */
const warningsShown = new Set<string>();
let warningsBox: HTMLElement | null = null;

/** Warning visible until the user closes it; does not block the app. */
function showWarning(msg: string) {
  if (!msg || warningsShown.has(msg)) return;
  warningsShown.add(msg);
  if (!warningsBox?.isConnected) document.body.append((warningsBox = h("div", { class: "warnings" })));
  const box = warningsBox;
  const el = h("div", { class: "warning", role: "alert" },
    h("span", { class: "warning-text" }, msg),
    h("button", { class: "icon-btn", "aria-label": t("common.close"), title: t("common.close"), onclick: () => el.remove() }, "×"));
  box.append(el);
}


/** Text to copy: the errors (all those shown) with a summary. */
function logText(p: Progress): string {
  const tail = p.failed > p.errors.length ? `\n${t("importErr.fullListIn", { path: p.log_file ?? "" })}` : "";
  return `PhotoApp — ${t("importErr.title", { count: p.failed })}\n${p.errors.join("\n")}${tail}`;
}
