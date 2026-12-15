// Virtualized grid with month headers: only the visible cells exist in the
// DOM, so it stays smooth even with hundreds of thousands of photos.
// Data stays in typed arrays (GridData): no object per item.
import { GridData, media, fmtMonth, h, keyCode } from "./api";
import { icon } from "./icons";
import { t } from "./i18n";
import { beginDrag, dropTarget } from "./dnd";

interface Row { y: number; h: number; header?: string; start: number; end: number }

/** A cell in the DOM (recycled when it leaves the screen). */
interface Cell {
  el: HTMLDivElement;
  img: HTMLImageElement;
  id: number;
  ver: number;
  flags: number;
  /** Variant of the assigned thumbnail (small 256 px or large). */
  small: boolean;
  hasSrc: boolean;
  /** `media.epoch` of the assigned thumbnail (changes with the backend cache). */
  epoch: number;
  /** New thumbnail loading while the old one stays visible. */
  pending: string;
  tries: number;
  timer: number;
  gen: number;
  /** Last position and size written to the style (avoids reading it back). */
  tf: string;
  sz: string;
}

const HEADER_H = 52;
const GAP = 2;
const OVERSCAN = 600;          // px rendered beyond the visible area
/** Pause after the last scroll/zoom after which thumbnails are loaded. */
const SETTLE_MS = 90;
/** Above this speed (screens per second) no thumbnails are requested. */
const FAST_SCREENS_PER_S = 3;
/** Retries for thumbnails that did not arrive (the server may be busy). */
const RETRY_MS = [500, 2000, 5000];
const POOL_MAX = 300;
export const MIN_THUMB = 70;
export const MAX_THUMB = 480;

/** Month (year × 12 + month) of an instant in seconds, without creating a Date. */
function monthKey(ts: number): number {
  // "Civil from days" algorithm (H. Hinnant), Gregorian calendar.
  const z = Math.floor(ts / 86400) + 719468;
  const era = Math.floor(z / 146097);
  const doe = z - era * 146097;
  const yoe = Math.floor((doe - Math.floor(doe / 1460) + Math.floor(doe / 36524) - Math.floor(doe / 146096)) / 365);
  const doy = doe - (365 * yoe + Math.floor(yoe / 4) - Math.floor(yoe / 100));
  const mp = Math.floor((5 * doy + 2) / 153);
  const m = mp < 10 ? mp + 3 : mp - 9;
  const y = yoe + era * 400 + (m <= 2 ? 1 : 0);
  return y * 12 + (m - 1);
}

/** Already formatted month names (key: year × 12 + month). */
const monthLabels = new Map<number, string>();
function monthLabel(key: number, ts: number): string {
  let s = monthLabels.get(key);
  if (s === undefined) monthLabels.set(key, (s = fmtMonth(ts)));
  return s;
}

// Decorative elements of the cells: created once and cloned.
let TPL: { video: HTMLElement; raw: HTMLElement; live: HTMLElement; fav: HTMLElement } | null = null;
const tpl = () => (TPL ??= {
  video: h("span", { class: "badge bl" }, icon("play", 15, true)),
  raw: h("span", { class: "badge tr" }, "RAW"),
  live: h("span", { class: "badge tl" }, icon("live", 15, true)),
  fav: h("button", { class: "fav-btn on", title: t("fav.remove") }, icon("heartFill", 17, true)),
});

export class Grid {
  readonly el: HTMLDivElement;
  private inner: HTMLDivElement;
  private data = GridData.empty();
  private rows: Row[] = [];
  private cols = 1;
  private cell = 100;
  private nodes = new Map<number, Cell>();
  private headerNodes = new Map<string, HTMLElement>();
  private cellOf = new WeakMap<Element, Cell>();
  private pool: Cell[] = [];
  private gen = 0;
  private headers = true;
  private raf = 0;
  private lastClicked = -1;
  private months = new Int32Array(0);
  private indexById: Map<number, number> | null = null;
  private idList: number[] | null = null;
  private lastWidth = -1;
  private zoomRaf = 0;
  private zoomFactor = 1;
  /** Thumbnail variant for new cells: changes only when zoom has stopped. */
  private small = false;
  private zooming = false;
  private fast = false;
  private lastScrollTop = 0;
  private lastScrollT = 0;
  private settleTimer = 0;
  /** Single "empty" heart shown on the cell under the mouse. */
  private hoverHeart = h("button", { class: "fav-btn", title: t("fav.add") }, icon("heart", 17, true));
  targetSize = 180;
  selection = new Set<number>();
  onOpen: (index: number) => void = () => {};
  onSelect: () => void = () => {};
  onContext: (ev: MouseEvent, index: number) => void = () => {};
  /** Click on a thumbnail's heart (the heart is already updated). */
  onFavorite: (id: number, value: boolean) => void = () => {};
  /** If set (album in custom order), photos are reordered by dragging them. */
  onReorder: ((ids: number[], before: number | null) => void) | null = null;

  constructor() {
    this.inner = h("div", { class: "grid-inner" });
    this.el = h("div", { class: "grid", tabindex: "0" }, this.inner);
    this.el.addEventListener("scroll", () => this.onScroll(), { passive: true });
    // Recompute the layout only if the width changes.
    new ResizeObserver(() => {
      if (this.el.clientWidth !== this.lastWidth) this.layout();
      this.render();
    }).observe(this.el);
    this.el.addEventListener("keydown", (e) => this.onKey(e));
    // Pinch/ctrl+wheel to change the thumbnail size.
    // Events accumulate and are applied once per frame.
    this.el.addEventListener("wheel", (e) => {
      if (!e.ctrlKey) return;
      e.preventDefault();
      if (!e.deltaY) return;
      this.zoomFactor *= Math.exp(-e.deltaY * 0.01);
      if (this.zoomRaf) return;
      this.zoomRaf = requestAnimationFrame(() => {
        this.zoomRaf = 0;
        const f = this.zoomFactor;
        this.zoomFactor = 1;
        this.setSize(this.targetSize * f);
      });
    }, { passive: false });
    this.setupEvents();
  }

  get length() { return this.data.n; }
  /** Ids in display order. Must not be modified: whoever changes it makes a copy. */
  ids(): readonly number[] { return (this.idList ??= this.data.ids()); }
  selectedIds() { return [...this.selection]; }
  /** True while the user scrolls or zooms (better not to reload the view). */
  get busy() { return this.zooming || performance.now() - this.lastScrollT < 400; }

  indexOf(id: number): number {
    if (!this.indexById) {
      const m = new Map<number, number>();
      for (let i = 0; i < this.data.n; i++) m.set(this.data.id(i), i);
      this.indexById = m;
    }
    return this.indexById.get(id) ?? -1;
  }

  /** Date and version of an item (for the viewer placeholder). */
  peek(id: number): { takenAt: number; ver: number } | null {
    const i = this.indexOf(id);
    return i < 0 ? null : { takenAt: this.data.takenAt(i), ver: this.data.ver(i) };
  }

  /** Id of the last clicked item (anchor of the Shift selection). */
  private lastId(): number | undefined {
    return this.lastClicked >= 0 && this.lastClicked < this.data.n ? this.data.id(this.lastClicked) : undefined;
  }

  /** Selects only `id`, if it was not already selected (right click, drag). */
  private ensureSelected(id: number) {
    if (this.selection.has(id)) return;
    this.selection.clear();
    this.selection.add(id);
    this.render();
    this.onSelect();
  }

  setItems(data: GridData, opts: { headers?: boolean; keepScroll?: boolean } = {}) {
    const prev = this.el.scrollTop;
    const lastId = this.lastId();
    this.setData(data);
    this.headers = opts.headers ?? true;
    for (const id of [...this.selection]) if (this.indexOf(id) < 0) this.selection.delete(id);
    // Index of the last clicked item in the new list (or none).
    this.lastClicked = opts.keepScroll && lastId !== undefined ? this.indexOf(lastId) : -1;
    // Existing cells are reused by render() (key: id).
    this.layout();
    this.el.scrollTop = opts.keepScroll ? prev : 0;
    this.render();
    this.onSelect();
  }

  private setData(data: GridData) {
    this.data = data;
    this.indexById = null;
    this.idList = null;
    const months = new Int32Array(data.n);
    for (let i = 0; i < data.n; i++) months[i] = monthKey(data.takenAt(i));
    this.months = months;
  }

  /** Updates the favorite in place, without reloading the view. */
  patch(ids: number[], change: { fav: boolean }) {
    for (const id of ids) {
      const i = this.indexOf(id);
      if (i < 0) continue;
      this.data.setFav(i, change.fav);
      const c = this.nodes.get(id);
      if (c) this.decorate(c, this.data.flags(i));
    }
  }

  /** Replaces the data of some items (e.g. new version after an edit). */
  update(fresh: GridData) {
    for (let j = 0; j < fresh.n; j++) {
      const i = this.indexOf(fresh.id(j));
      if (i >= 0 && fresh.takenAt(j) === this.data.takenAt(i)) this.data.copyFrom(i, fresh, j);
    }
    this.render();
  }

  /** Removes items from the view (trash, hidden, removed from the album…). */
  remove(ids: number[]) {
    if (!ids.length) return;
    const gone = new Set(ids);
    const lastId = this.lastId();
    const d = this.data;
    this.setData(d.filter((i) => !gone.has(d.id(i))));
    for (const id of ids) this.selection.delete(id);
    this.lastClicked = lastId !== undefined && !gone.has(lastId) ? this.indexOf(lastId) : -1;
    const top = this.el.scrollTop;
    this.layout();
    this.el.scrollTop = top;
    this.render();
    this.onSelect();
  }

  setSize(px: number) {
    const anchor = this.firstVisibleIndex();
    this.targetSize = Math.max(MIN_THUMB, Math.min(MAX_THUMB, px));
    // During zoom no new requests and no variant changes: they are
    // loaded when the gesture stops.
    this.zooming = true;
    this.settleSoon();
    this.layout();
    this.scrollToIndex(anchor, false);
    this.render();
  }

  private layout() {
    this.lastWidth = this.el.clientWidth;
    const width = this.el.clientWidth - 24;
    // Grid not visible (e.g. map open): no stale rows left around.
    if (width <= 0) { this.rows = []; return; }
    this.cols = Math.max(1, Math.round(width / this.targetSize));
    this.cell = (width - GAP * (this.cols - 1)) / this.cols;
    if (!this.zooming) this.small = this.wantSmall();
    const rows: Row[] = [];
    const n = this.data.n;
    let y = 0;
    let i = 0;
    let month = -1;
    while (i < n) {
      if (this.headers) {
        const m = this.months[i];
        if (m !== month) {
          month = m;
          rows.push({ y, h: HEADER_H, header: monthLabel(m, this.data.takenAt(i)), start: i, end: i });
          y += HEADER_H;
        }
      }
      let end = Math.min(n, i + this.cols);
      if (this.headers) {
        // The row breaks at a month change.
        for (let j = i + 1; j < end; j++) if (this.months[j] !== month) { end = j; break; }
      }
      rows.push({ y, h: this.cell + GAP, start: i, end });
      y += this.cell + GAP;
      i = end;
    }
    this.rows = rows;
    this.inner.style.height = `${y + 40}px`;
  }

  /** Small cells: 256 px thumbnail (fills the cell on the short side). */
  private wantSmall() { return this.cell * devicePixelRatio <= 170; }

  private onScroll() {
    const now = performance.now();
    const top = this.el.scrollTop;
    const dt = now - this.lastScrollT;
    if (dt > 0 && dt < 200) {
      const speed = (Math.abs(top - this.lastScrollTop) / dt) * 1000;
      const fast = speed > FAST_SCREENS_PER_S * Math.max(1, this.el.clientHeight);
      if (fast !== this.fast) { this.fast = fast; this.el.classList.toggle("fast", fast); }
    }
    this.lastScrollT = now;
    this.lastScrollTop = top;
    this.settleSoon();
    this.schedule();
  }

  private settleSoon() {
    clearTimeout(this.settleTimer);
    this.settleTimer = window.setTimeout(() => this.settle(), SETTLE_MS);
  }

  /** Gesture finished: right variant and thumbnails for all visible cells. */
  private settle() {
    this.settleTimer = 0;
    const wasZooming = this.zooming;
    this.zooming = false;
    if (this.fast) { this.fast = false; this.el.classList.remove("fast"); }
    if (wasZooming) this.small = this.wantSmall();
    this.render();
  }

  private schedule() {
    if (this.raf) return;
    this.raf = requestAnimationFrame(() => { this.raf = 0; this.render(); });
  }

  private rowAt(y: number): number {
    let lo = 0, hi = this.rows.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (this.rows[mid].y <= y) lo = mid; else hi = mid - 1;
    }
    return lo;
  }

  private rowOf(index: number): number {
    // Rows are sorted by index: binary search on the start.
    let lo = 0, hi = this.rows.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (this.rows[mid].start <= index) lo = mid; else hi = mid - 1;
    }
    // A header has start = end: the row of cells is the next one.
    while (lo < this.rows.length && this.rows[lo].header) lo++;
    const r = this.rows[lo];
    return r && index >= r.start && index < r.end ? lo : -1;
  }

  private firstVisibleIndex(): number {
    if (!this.rows.length) return 0;
    return this.rows[this.rowAt(this.el.scrollTop)].start;
  }

  scrollToIndex(index: number, onlyIfHidden = true) {
    const ri = this.rowOf(index);
    if (ri < 0) return;
    const r = this.rows[ri];
    const top = this.el.scrollTop, bottom = top + this.el.clientHeight;
    if (onlyIfHidden && r.y >= top && r.y + r.h <= bottom) return;
    this.el.scrollTop = Math.max(0, r.y - (onlyIfHidden ? this.el.clientHeight / 2 : 0));
  }

  render() {
    const gen = ++this.gen;
    if (!this.rows.length) {
      for (const c of this.nodes.values()) this.recycle(c);
      this.nodes.clear();
      for (const n of this.headerNodes.values()) n.remove();
      this.headerNodes.clear();
      return;
    }
    const top = this.el.scrollTop - OVERSCAN;
    const bottom = this.el.scrollTop + this.el.clientHeight + OVERSCAN;
    const defer = this.zooming || this.fast;
    const epoch = media.epoch;
    const keepHeaders = new Set<string>();
    const sz = `${this.cell}px`;
    const d = this.data;
    for (let ri = this.rowAt(Math.max(0, top)); ri < this.rows.length && this.rows[ri].y < bottom; ri++) {
      const r = this.rows[ri];
      if (r.header) {
        const key = `h${r.start}:${r.header}`;
        keepHeaders.add(key);
        let n = this.headerNodes.get(key);
        if (!n) {
          n = h("div", { class: "grid-header" }, r.header);
          this.inner.append(n);
          this.headerNodes.set(key, n);
        }
        n.style.top = `${r.y}px`;
        continue;
      }
      for (let i = r.start; i < r.end; i++) {
        const id = d.id(i);
        let c = this.nodes.get(id);
        if (!c) {
          c = this.take(id, d.ver(i), d.flags(i));
          this.nodes.set(id, c);
        }
        // Photo edited or backend cache renewed: new thumbnail,
        // with the old one visible until the new one is ready.
        let stale = c.hasSrc && c.small && !this.small;
        if (c.ver !== d.ver(i) || c.epoch !== epoch) {
          c.ver = d.ver(i);
          c.tries = 0;
          stale = c.hasSrc;
        }
        if (c.flags !== d.flags(i)) this.decorate(c, d.flags(i));
        c.gen = gen;
        // Thumbnail: right away when scrolling slowly, otherwise when the gesture ends.
        // Small cells switch to the large variant only when zoom has stopped.
        if (!defer && (!c.hasSrc || stale)) this.setSrc(c, stale);
        const col = i - r.start;
        const tf = `translate(${col * (this.cell + GAP)}px, ${r.y}px)`;
        if (c.tf !== tf) c.el.style.transform = c.tf = tf;
        if (c.sz !== sz) { c.el.style.width = c.el.style.height = c.sz = sz; }
        const sel = this.selection.has(id);
        if (c.el.classList.contains("selected") !== sel) c.el.classList.toggle("selected", sel);
      }
    }
    for (const [id, c] of this.nodes) if (c.gen !== gen) { this.recycle(c); this.nodes.delete(id); }
    for (const [k, n] of this.headerNodes) if (!keepHeaders.has(k)) { n.remove(); this.headerNodes.delete(k); }
  }

  /** Cell for an item: from the pool of those that left the screen, or new. */
  private take(id: number, ver: number, flags: number): Cell {
    let c = this.pool.pop();
    if (!c) {
      const img = document.createElement("img");
      img.decoding = "async";
      img.draggable = false;
      img.alt = "";
      const el = document.createElement("div");
      el.className = "cell";
      el.append(img);
      c = { el, img, id, ver, flags: -1, small: this.small, hasSrc: false, epoch: 0, pending: "", tries: 0, timer: 0, gen: 0, tf: "", sz: "" };
      this.cellOf.set(el, c);
    }
    c.id = id;
    c.ver = ver;
    c.hasSrc = false;
    c.pending = "";
    c.epoch = media.epoch;
    c.tries = 0;
    c.el.dataset.id = String(id);
    c.flags = -1;
    this.decorate(c, flags);
    this.inner.append(c.el);
    return c;
  }

  private recycle(c: Cell) {
    clearTimeout(c.timer);
    c.timer = 0;
    // Stops the download: the cell is no longer needed.
    // (removing the attribute fires no "error" event, unlike src="")
    if (c.hasSrc) c.img.removeAttribute("src");
    c.hasSrc = false;
    c.pending = "";
    c.img.className = "";
    c.el.className = "cell";
    c.el.remove();
    if (this.pool.length < POOL_MAX) this.pool.push(c);
  }

  /** Cell icons (type, Live, favorite) according to the flags. */
  private decorate(c: Cell, flags: number) {
    if (c.flags === flags) return;
    c.flags = flags;
    const T = tpl();
    const parts: Node[] = [c.img];
    const kind = flags & 3;
    if (kind === 2) parts.push(T.video.cloneNode(true));
    else if (kind === 1) parts.push(T.raw.cloneNode(true));
    if (flags & 8) parts.push(T.live.cloneNode(true));
    if (flags & 4) parts.push(T.fav.cloneNode(true));
    c.el.replaceChildren(...parts);
  }

  /**
   * Assigns the thumbnail. `keep`: the cell already shows one (small
   * variant, previous version): it stays visible until the new one is
   * decoded, then they swap without a fade.
   */
  private setSrc(c: Cell, keep = false) {
    c.small = this.small;
    c.hasSrc = true;
    c.epoch = media.epoch;
    const url = media.thumb(c.id, c.ver, c.small, c.tries);
    if (keep && c.img.classList.contains("loaded")) {
      c.pending = url;
      const pre = new Image();
      pre.decoding = "async";
      pre.src = url;
      const swap = (ok: boolean) => {
        if (c.pending !== url) return; // cell recycled or another thumbnail requested
        c.pending = "";
        if (ok) { c.img.classList.add("instant"); c.img.src = url; }
        else this.setSrc(c); // error: normal path, with the retries
      };
      pre.decode().then(() => swap(true), () => swap(false));
      return;
    }
    c.pending = "";
    c.img.classList.remove("loaded", "instant", "broken");
    c.img.src = url;
    // Already in memory: no fade.
    if (c.img.complete && c.img.naturalWidth) c.img.classList.add("loaded", "instant");
  }

  private onImgError(img: HTMLImageElement) {
    const c = img.parentElement ? this.cellOf.get(img.parentElement) : undefined;
    if (!c || !c.hasSrc || !img.getAttribute("src")) return;
    if (c.tries >= RETRY_MS.length) { img.classList.add("broken"); return; }
    const id = c.id;
    const delay = RETRY_MS[c.tries++];
    clearTimeout(c.timer);
    c.timer = window.setTimeout(() => {
      c.timer = 0;
      if (c.id === id && this.nodes.get(id) === c) this.setSrc(c);
    }, delay);
  }

  // ---------- Events (delegated to the root) ----------

  private cellAt(target: EventTarget | null): Cell | undefined {
    const el = (target as Element | null)?.closest?.(".cell");
    return el ? this.cellOf.get(el) : undefined;
  }

  private setupEvents() {
    const root = this.el;
    // load/error do not bubble: they are listened to in the capture phase.
    root.addEventListener("load", (e) => {
      const img = e.target as HTMLElement;
      if (img.tagName === "IMG") img.classList.add("loaded");
    }, true);
    root.addEventListener("error", (e) => {
      const img = e.target as HTMLElement;
      if (img.tagName === "IMG") this.onImgError(img as HTMLImageElement);
    }, true);
    root.addEventListener("mouseover", (e) => {
      const c = this.cellAt(e.target);
      if (!c || c.flags & 4) { this.hoverHeart.remove(); return; }
      if (this.hoverHeart.parentElement !== c.el) c.el.append(this.hoverHeart);
    });
    root.addEventListener("mouseleave", () => this.hoverHeart.remove());
    root.addEventListener("mousedown", (e) => {
      if ((e.target as Element).closest?.(".fav-btn")) e.stopPropagation();
    });
    root.addEventListener("click", (e) => {
      const c = this.cellAt(e.target);
      if (!c) return;
      if ((e.target as Element).closest(".fav-btn")) {
        e.stopPropagation();
        const v = !(c.flags & 4);
        this.hoverHeart.remove();
        this.patch([c.id], { fav: v });
        if (!v) c.el.append(this.hoverHeart);
        this.onFavorite(c.id, v);
        return;
      }
      const i = this.indexOf(c.id);
      if (i >= 0) this.click(e, i);
    });
    root.addEventListener("dblclick", (e) => {
      if ((e.target as Element).closest?.(".fav-btn")) return;
      const c = this.cellAt(e.target);
      const i = c ? this.indexOf(c.id) : -1;
      if (i >= 0) this.onOpen(i);
    });
    root.addEventListener("contextmenu", (e) => {
      const c = this.cellAt(e.target);
      if (!c) return;
      e.preventDefault();
      const i = this.indexOf(c.id);
      if (i < 0) return;
      this.ensureSelected(c.id);
      this.onContext(e, i);
    });
    // Dragging the selection to an album in the sidebar
    // (or, in albums with custom order, between photos).
    root.addEventListener("pointerdown", (e) => {
      const c = this.cellAt(e.target);
      if (!c || (e.target as Element).closest(".fav-btn") || e.shiftKey || e.metaKey || e.ctrlKey) return;
      beginDrag(e, () => {
        this.ensureSelected(c.id);
        // In display order.
        const d = this.data, ids: number[] = [];
        for (let i = 0; i < d.n; i++) if (this.selection.has(d.id(i))) ids.push(d.id(i));
        return ids.length ? { data: { kind: "photos", ids }, label: t("common.photos", { count: ids.length }) } : null;
      });
    });
    // Reorder: dropping on a photo, the selection goes before (left half) or after (right half).
    const side = (e: PointerEvent, c: Cell) => e.clientX - c.el.getBoundingClientRect().left < c.el.clientWidth / 2 ? "before" : "after";
    let marked: Cell | undefined;
    const unmark = () => { marked?.el.classList.remove("drop-before", "drop-after"); marked = undefined; };
    dropTarget(root, {
      over: (d, e, hit) => {
        const c = this.cellAt(hit);
        if (c !== marked) unmark();
        if (!c || !this.onReorder || d.kind !== "photos" || this.selection.has(c.id)) return false;
        const s = side(e, c);
        c.el.classList.toggle("drop-before", s === "before");
        c.el.classList.toggle("drop-after", s === "after");
        marked = c;
        return true;
      },
      leave: unmark,
      drop: (d, e, hit) => {
        const c = this.cellAt(hit);
        if (!c || !this.onReorder || this.selection.has(c.id)) return;
        const moved = new Set(d.ids);
        const data = this.data;
        let before: number | null = null;
        for (let i = this.indexOf(c.id) + (side(e, c) === "after" ? 1 : 0); i < data.n; i++) {
          if (!moved.has(data.id(i))) { before = data.id(i); break; }
        }
        this.onReorder(d.ids, before);
      },
    });
  }

  /** Same column in the row above/below (rows break at month changes). */
  private vertical(cur: number, dir: -1 | 1): number {
    const ri = this.rowOf(cur);
    if (ri < 0) return cur;
    const col = cur - this.rows[ri].start;
    for (let j = ri + dir; j >= 0 && j < this.rows.length; j += dir) {
      const r = this.rows[j];
      if (r.header) continue;
      return Math.min(r.start + col, r.end - 1);
    }
    return cur;
  }

  private click(e: MouseEvent, index: number) {
    const id = this.data.id(index);
    if (e.shiftKey && this.lastClicked >= 0) {
      const [a, b] = [Math.min(this.lastClicked, index), Math.max(this.lastClicked, index)];
      for (let i = a; i <= b; i++) this.selection.add(this.data.id(i));
    } else if (e.metaKey || e.ctrlKey) {
      if (this.selection.has(id)) this.selection.delete(id); else this.selection.add(id);
      this.lastClicked = index;
    } else {
      this.selection.clear();
      this.selection.add(id);
      this.lastClicked = index;
    }
    this.render();
    this.onSelect();
  }

  selectAll() {
    for (let i = 0; i < this.data.n; i++) this.selection.add(this.data.id(i));
    this.render();
    this.onSelect();
  }

  clearSelection() {
    this.selection.clear();
    this.lastClicked = -1;
    this.render();
    this.onSelect();
  }

  private onKey(e: KeyboardEvent) {
    // keyCode: works with non-Latin keyboards too (e.g. Cyrillic).
    if ((e.metaKey || e.ctrlKey) && keyCode(e) === "KeyA") { e.preventDefault(); this.selectAll(); return; }
    if (e.key === "Escape") { this.clearSelection(); return; }
    const n = this.data.n;
    const cur = this.lastClicked < n ? this.lastClicked : -1;
    // Enter or Space held down (e.g. after a menu item that brings focus
    // back here) do not open the viewer.
    if ((e.key === " " || e.key === "Enter") && e.repeat) { e.preventDefault(); return; }
    if ((e.key === " " || e.key === "Enter") && cur >= 0) { e.preventDefault(); this.onOpen(cur); return; }
    if (["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown"].includes(e.key) && n) {
      e.preventDefault();
      let next: number;
      if (cur < 0) next = 0;
      else if (e.key === "ArrowLeft") next = cur - 1;
      else if (e.key === "ArrowRight") next = cur + 1;
      else next = this.vertical(cur, e.key === "ArrowUp" ? -1 : 1);
      next = Math.max(0, Math.min(n - 1, next));
      this.selection.clear();
      this.selection.add(this.data.id(next));
      this.lastClicked = next;
      this.scrollToIndex(next);
      this.render();
      this.onSelect();
    }
  }
}
