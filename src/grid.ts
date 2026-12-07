// Griglia virtualizzata con intestazioni per mese: nel DOM esistono solo le
// celle visibili, quindi resta fluida anche con centinaia di migliaia di foto.
import { type GridItem, media, fmtMonth, h } from "./api";
import { icon } from "./icons";

interface Row { y: number; h: number; header?: string; start: number; end: number }

const HEADER_H = 52;
const GAP = 2;
const OVERSCAN = 600;          // px renderizzati oltre l'area visibile
export const MIN_THUMB = 70;
export const MAX_THUMB = 480;

function monthKey(ts: number): number {
  const d = new Date(ts * 1000);
  return d.getUTCFullYear() * 12 + d.getUTCMonth();
}

export class Grid {
  readonly el: HTMLDivElement;
  private inner: HTMLDivElement;
  private items: GridItem[] = [];
  private rows: Row[] = [];
  private cols = 1;
  private cell = 100;
  private nodes = new Map<string, HTMLElement>();
  private headers = true;
  private raf = 0;
  private lastClicked = -1;
  private months = new Int32Array(0);
  private indexById = new Map<number, number>();
  private idList: number[] = [];
  private lastWidth = -1;
  private zoomRaf = 0;
  private zoomFactor = 1;
  targetSize = 180;
  selection = new Set<number>();
  onOpen: (index: number) => void = () => {};
  onSelect: () => void = () => {};
  onContext: (ev: MouseEvent, index: number) => void = () => {};
  /** Clic sul cuore di una miniatura. */
  onFavorite: (id: number, value: boolean) => void = () => {};
  /** Se impostato (album in ordine personalizzato), le foto si riordinano trascinandole. */
  onReorder: ((ids: number[], before: number | null) => void) | null = null;

  constructor() {
    this.inner = h("div", { class: "grid-inner" });
    this.el = h("div", { class: "grid", tabindex: "0" }, this.inner);
    this.el.addEventListener("scroll", () => this.schedule(), { passive: true });
    // Ricalcola l'impaginazione solo se cambia la larghezza.
    new ResizeObserver(() => {
      if (this.el.clientWidth !== this.lastWidth) this.layout();
      this.render();
    }).observe(this.el);
    this.el.addEventListener("keydown", (e) => this.onKey(e));
    // Pinch/ctrl+rotella per cambiare la dimensione delle miniature.
    // Gli eventi si accumulano e si applicano una volta per fotogramma.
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
  }

  get length() { return this.items.length; }
  ids() { return this.idList; }
  selectedIds() { return [...this.selection]; }

  setItems(items: GridItem[], opts: { headers?: boolean; keepScroll?: boolean } = {}) {
    const prev = this.el.scrollTop;
    const lastId = this.lastClicked >= 0 ? this.items[this.lastClicked]?.[0] : undefined;
    this.items = items;
    this.headers = opts.headers ?? true;
    this.months = new Int32Array(items.length);
    for (let i = 0; i < items.length; i++) this.months[i] = monthKey(items[i][1]);
    const ids = new Map(items.map((x, i) => [x[0], i]));
    this.indexById = ids;
    this.idList = items.map((x) => x[0]);
    for (const id of [...this.selection]) if (!ids.has(id)) this.selection.delete(id);
    // Indice dell'ultimo elemento cliccato nella nuova lista (o nessuno).
    this.lastClicked = opts.keepScroll && lastId !== undefined ? ids.get(lastId) ?? -1 : -1;
    // Le celle esistenti vengono riusate da render() se la chiave non cambia.
    this.layout();
    this.el.scrollTop = opts.keepScroll ? prev : 0;
    this.render();
    this.onSelect();
  }

  setSize(px: number) {
    const anchor = this.firstVisibleIndex();
    this.targetSize = Math.max(MIN_THUMB, Math.min(MAX_THUMB, px));
    this.layout();
    this.scrollToIndex(anchor, false);
    this.render();
  }

  private layout() {
    this.lastWidth = this.el.clientWidth;
    const width = this.el.clientWidth - 24;
    // Griglia non visibile (es. mappa aperta): niente righe vecchie in giro.
    if (width <= 0) { this.rows = []; return; }
    this.cols = Math.max(1, Math.round(width / this.targetSize));
    this.cell = (width - GAP * (this.cols - 1)) / this.cols;
    const rows: Row[] = [];
    let y = 0;
    let i = 0;
    let month = -1;
    while (i < this.items.length) {
      if (this.headers) {
        const m = this.months[i];
        if (m !== month) {
          month = m;
          rows.push({ y, h: HEADER_H, header: fmtMonth(this.items[i][1]), start: i, end: i });
          y += HEADER_H;
        }
      }
      let end = Math.min(this.items.length, i + this.cols);
      if (this.headers) {
        // La riga si interrompe al cambio di mese.
        for (let j = i + 1; j < end; j++) if (this.months[j] !== month) { end = j; break; }
      }
      rows.push({ y, h: this.cell + GAP, start: i, end });
      y += this.cell + GAP;
      i = end;
    }
    this.rows = rows;
    this.inner.style.height = `${y + 40}px`;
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

  private firstVisibleIndex(): number {
    if (!this.rows.length) return 0;
    return this.rows[this.rowAt(this.el.scrollTop)].start;
  }

  scrollToIndex(index: number, onlyIfHidden = true) {
    const r = this.rows.find((r) => !r.header && index >= r.start && index < r.end);
    if (!r) return;
    const top = this.el.scrollTop, bottom = top + this.el.clientHeight;
    if (onlyIfHidden && r.y >= top && r.y + r.h <= bottom) return;
    this.el.scrollTop = Math.max(0, r.y - (onlyIfHidden ? this.el.clientHeight / 2 : 0));
  }

  render() {
    if (!this.rows.length) {
      for (const n of this.nodes.values()) n.remove();
      this.nodes.clear();
      return;
    }
    const top = this.el.scrollTop - OVERSCAN;
    const bottom = this.el.scrollTop + this.el.clientHeight + OVERSCAN;
    const keep = new Set<string>();
    // Celle piccole: miniatura da 256 px (riempie la cella sul lato corto).
    const small = this.cell * devicePixelRatio <= 170;
    for (let ri = this.rowAt(Math.max(0, top)); ri < this.rows.length && this.rows[ri].y < bottom; ri++) {
      const r = this.rows[ri];
      if (r.header) {
        const key = `h${r.start}:${r.header}`;
        keep.add(key);
        let n = this.nodes.get(key);
        if (!n) {
          n = h("div", { class: "grid-header" }, r.header);
          this.inner.append(n);
          this.nodes.set(key, n);
        }
        n.style.top = `${r.y}px`;
        continue;
      }
      for (let i = r.start; i < r.end; i++) {
        const it = this.items[i];
        const key = `c${it[0]}.${it[7]}.${it[5] ? 1 : 0}.${it[4]}.${small ? "s" : "l"}`;
        keep.add(key);
        let n = this.nodes.get(key);
        if (!n) {
          n = this.makeCell(it, small);
          this.inner.append(n);
          this.nodes.set(key, n);
        }
        const col = i - r.start;
        const tf = `translate(${col * (this.cell + GAP)}px, ${r.y}px)`;
        if (n.style.transform !== tf) n.style.transform = tf;
        const sz = `${this.cell}px`;
        if (n.style.width !== sz) n.style.width = n.style.height = sz;
        n.classList.toggle("selected", this.selection.has(it[0]));
      }
    }
    for (const [k, n] of this.nodes) if (!keep.has(k)) { n.remove(); this.nodes.delete(k); }
  }

  private makeCell(it: GridItem, small: boolean): HTMLElement {
    const [id, , , , kind, fav, live, ver] = it;
    const img = h("img", { src: media.thumb(id, ver, small), loading: "lazy", decoding: "async", draggable: "false" });
    img.addEventListener("error", () => img.classList.add("broken"), { once: true });
    img.addEventListener("load", () => img.classList.add("loaded"), { once: true });
    const cell = h("div", { class: "cell", draggable: "true" }, img);
    // Trascinamento verso un album nella barra laterale.
    cell.addEventListener("dragstart", (e) => {
      if (!this.selection.has(id)) { this.selection.clear(); this.selection.add(id); this.render(); this.onSelect(); }
      e.dataTransfer?.setData("text/plain", `${this.selection.size} foto`);
      e.dataTransfer?.setData("application/x-photos", "1");
    });
    // Riordino: rilasciando su una foto, la selezione va prima (metà sinistra) o dopo (metà destra).
    const side = (e: DragEvent) => e.offsetX < cell.clientWidth / 2 ? "before" : "after";
    cell.addEventListener("dragover", (e) => {
      if (!this.onReorder || !e.dataTransfer?.types.includes("application/x-photos") || this.selection.has(id)) return;
      e.preventDefault();
      cell.classList.toggle("drop-before", side(e) === "before");
      cell.classList.toggle("drop-after", side(e) === "after");
    });
    cell.addEventListener("dragleave", () => cell.classList.remove("drop-before", "drop-after"));
    cell.addEventListener("drop", (e) => {
      cell.classList.remove("drop-before", "drop-after");
      if (!this.onReorder || this.selection.has(id)) return;
      e.preventDefault();
      const order = this.ids();
      const i = order.indexOf(id) + (side(e) === "after" ? 1 : 0);
      const before = order.slice(i).find((x) => !this.selection.has(x)) ?? null;
      this.onReorder(order.filter((x) => this.selection.has(x)), before);
    });
    if (kind === "video") cell.append(h("span", { class: "badge bl" }, icon("play", 15)));
    if (kind === "raw") cell.append(h("span", { class: "badge tr" }, "RAW"));
    if (live) cell.append(h("span", { class: "badge tl" }, icon("live", 15)));
    // Cuore in basso a destra: pieno se preferito, altrimenti visibile al passaggio del mouse.
    let isFav = fav;
    const heart = h("button", { class: `fav-btn${isFav ? " on" : ""}`, title: isFav ? "Togli dai preferiti" : "Aggiungi ai preferiti" }, icon(isFav ? "heartFill" : "heart", 17));
    heart.addEventListener("mousedown", (e) => e.stopPropagation());
    heart.addEventListener("dblclick", (e) => e.stopPropagation());
    heart.addEventListener("click", (e) => {
      e.stopPropagation();
      isFav = !isFav;
      heart.classList.toggle("on", isFav);
      heart.title = isFav ? "Togli dai preferiti" : "Aggiungi ai preferiti";
      heart.replaceChildren(icon(isFav ? "heartFill" : "heart", 17));
      this.onFavorite(id, isFav);
    });
    cell.append(heart);
    // L'indice si cerca al momento: le celle sopravvivono ai cambi di lista.
    const at = () => this.indexById.get(id) ?? -1;
    cell.addEventListener("click", (e) => { const i = at(); if (i >= 0) this.click(e, i); });
    cell.addEventListener("dblclick", () => { const i = at(); if (i >= 0) this.onOpen(i); });
    cell.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      const i = at();
      if (i < 0) return;
      if (!this.selection.has(id)) { this.selection.clear(); this.selection.add(id); this.render(); this.onSelect(); }
      this.onContext(e, i);
    });
    return cell;
  }

  /** Stessa colonna nella riga sopra/sotto (le righe si spezzano ai cambi di mese). */
  private vertical(cur: number, dir: -1 | 1): number {
    const ri = this.rows.findIndex((r) => !r.header && cur >= r.start && cur < r.end);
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
    const id = this.items[index][0];
    if (e.shiftKey && this.lastClicked >= 0) {
      const [a, b] = [Math.min(this.lastClicked, index), Math.max(this.lastClicked, index)];
      for (let i = a; i <= b; i++) this.selection.add(this.items[i][0]);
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
    for (const it of this.items) this.selection.add(it[0]);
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
    if ((e.metaKey || e.ctrlKey) && e.key === "a") { e.preventDefault(); this.selectAll(); return; }
    if (e.key === "Escape") { this.clearSelection(); return; }
    const cur = this.lastClicked < this.items.length ? this.lastClicked : -1;
    if ((e.key === " " || e.key === "Enter") && cur >= 0) { e.preventDefault(); this.onOpen(cur); return; }
    if (["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown"].includes(e.key) && this.items.length) {
      e.preventDefault();
      let next: number;
      if (cur < 0) next = 0;
      else if (e.key === "ArrowLeft") next = cur - 1;
      else if (e.key === "ArrowRight") next = cur + 1;
      else next = this.vertical(cur, e.key === "ArrowUp" ? -1 : 1);
      next = Math.max(0, Math.min(this.items.length - 1, next));
      this.selection.clear();
      this.selection.add(this.items[next][0]);
      this.lastClicked = next;
      this.scrollToIndex(next);
      this.render();
      this.onSelect();
    }
  }
}
