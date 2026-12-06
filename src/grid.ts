// Griglia virtualizzata con intestazioni per mese: nel DOM esistono solo le
// celle visibili, quindi resta fluida anche con centinaia di migliaia di foto.
import { type GridItem, media, fmtMonth, h } from "./api";
import { icon } from "./icons";

interface Row { y: number; h: number; header?: string; start: number; end: number }

const HEADER_H = 52;
const GAP = 2;
const OVERSCAN = 600;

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
  targetSize = 180;
  selection = new Set<number>();
  onOpen: (index: number) => void = () => {};
  onSelect: () => void = () => {};
  onContext: (ev: MouseEvent, index: number) => void = () => {};

  constructor() {
    this.inner = h("div", { class: "grid-inner" });
    this.el = h("div", { class: "grid", tabindex: "0" }, this.inner);
    this.el.addEventListener("scroll", () => this.schedule(), { passive: true });
    new ResizeObserver(() => { this.layout(); this.render(); }).observe(this.el);
    this.el.addEventListener("keydown", (e) => this.onKey(e));
    // Pinch/ctrl+rotella per cambiare la dimensione delle miniature.
    this.el.addEventListener("wheel", (e) => {
      if (!e.ctrlKey) return;
      e.preventDefault();
      this.setSize(this.targetSize * (e.deltaY < 0 ? 1.08 : 0.92));
    }, { passive: false });
  }

  get length() { return this.items.length; }
  item(i: number) { return this.items[i]; }
  ids() { return this.items.map((x) => x[0]); }
  selectedIds() { return [...this.selection]; }

  setItems(items: GridItem[], opts: { headers?: boolean; keepScroll?: boolean; scrollToEnd?: boolean } = {}) {
    const prev = this.el.scrollTop;
    this.items = items;
    this.headers = opts.headers ?? true;
    const ids = new Set(items.map((x) => x[0]));
    for (const id of [...this.selection]) if (!ids.has(id)) this.selection.delete(id);
    for (const n of this.nodes.values()) n.remove();
    this.nodes.clear();
    this.layout();
    if (opts.keepScroll) this.el.scrollTop = prev;
    else if (opts.scrollToEnd) this.el.scrollTop = this.el.scrollHeight;
    else this.el.scrollTop = 0;
    this.render();
    this.onSelect();
  }

  setSize(px: number) {
    const anchor = this.firstVisibleIndex();
    this.targetSize = Math.max(70, Math.min(480, px));
    this.layout();
    this.scrollToIndex(anchor, false);
    this.render();
  }

  private layout() {
    const width = this.el.clientWidth - 24;
    if (width <= 0) return;
    this.cols = Math.max(1, Math.round(width / this.targetSize));
    this.cell = (width - GAP * (this.cols - 1)) / this.cols;
    const rows: Row[] = [];
    let y = 0;
    let i = 0;
    let month = -1;
    while (i < this.items.length) {
      if (this.headers) {
        const m = monthKey(this.items[i][1]);
        if (m !== month) {
          month = m;
          rows.push({ y, h: HEADER_H, header: fmtMonth(this.items[i][1]), start: i, end: i });
          y += HEADER_H;
        }
      }
      let end = Math.min(this.items.length, i + this.cols);
      if (this.headers) {
        // La riga si interrompe al cambio di mese.
        for (let j = i + 1; j < end; j++) if (monthKey(this.items[j][1]) !== month) { end = j; break; }
      }
      rows.push({ y, h: this.cell + GAP, start: i, end });
      y += this.cell + GAP;
      i = end;
    }
    this.rows = rows;
    this.inner.style.height = `${y + 40}px`;
    for (const n of this.nodes.values()) n.remove();
    this.nodes.clear();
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
    for (let ri = this.rowAt(Math.max(0, top)); ri < this.rows.length && this.rows[ri].y < bottom; ri++) {
      const r = this.rows[ri];
      if (r.header) {
        const key = `h${r.start}`;
        keep.add(key);
        if (!this.nodes.has(key)) {
          const n = h("div", { class: "grid-header", style: `top:${r.y}px` }, r.header);
          this.inner.append(n);
          this.nodes.set(key, n);
        }
        continue;
      }
      for (let i = r.start; i < r.end; i++) {
        const it = this.items[i];
        const key = `c${it[0]}.${it[7]}`;
        keep.add(key);
        let n = this.nodes.get(key);
        if (!n) {
          n = this.makeCell(it, i);
          this.inner.append(n);
          this.nodes.set(key, n);
        }
        const col = i - r.start;
        n.style.transform = `translate(${col * (this.cell + GAP)}px, ${r.y}px)`;
        n.style.width = n.style.height = `${this.cell}px`;
        n.classList.toggle("selected", this.selection.has(it[0]));
      }
    }
    for (const [k, n] of this.nodes) if (!keep.has(k)) { n.remove(); this.nodes.delete(k); }
  }

  private makeCell(it: GridItem, index: number): HTMLElement {
    const [id, , , , kind, fav, live, ver] = it;
    const img = h("img", { src: media.thumb(id, ver), loading: "lazy", decoding: "async", draggable: false });
    img.addEventListener("error", () => img.classList.add("broken"), { once: true });
    img.addEventListener("load", () => img.classList.add("loaded"), { once: true });
    const cell = h("div", { class: "cell", "data-index": String(index), draggable: "true" }, img);
    // Trascinamento verso un album nella barra laterale.
    cell.addEventListener("dragstart", (e) => {
      if (!this.selection.has(id)) { this.selection.clear(); this.selection.add(id); this.render(); this.onSelect(); }
      e.dataTransfer?.setData("text/plain", `${this.selection.size} foto`);
    });
    if (kind === "video") cell.append(h("span", { class: "badge br" }, icon("play", 15)));
    if (kind === "raw") cell.append(h("span", { class: "badge tr" }, "RAW"));
    if (live) cell.append(h("span", { class: "badge tl" }, icon("live", 15)));
    if (fav) cell.append(h("span", { class: "badge bl heart" }, icon("heartFill", 15)));
    cell.addEventListener("click", (e) => this.click(e, this.items.findIndex((x) => x[0] === id)));
    cell.addEventListener("dblclick", () => this.onOpen(this.items.findIndex((x) => x[0] === id)));
    cell.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      const i = this.items.findIndex((x) => x[0] === id);
      if (!this.selection.has(id)) { this.selection.clear(); this.selection.add(id); this.render(); this.onSelect(); }
      this.onContext(e, i);
    });
    return cell;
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
    this.render();
    this.onSelect();
  }

  private onKey(e: KeyboardEvent) {
    if ((e.metaKey || e.ctrlKey) && e.key === "a") { e.preventDefault(); this.selectAll(); return; }
    if (e.key === "Escape") { this.clearSelection(); return; }
    const cur = this.lastClicked;
    if ((e.key === " " || e.key === "Enter") && cur >= 0) { e.preventDefault(); this.onOpen(cur); return; }
    const delta = { ArrowLeft: -1, ArrowRight: 1, ArrowUp: -this.cols, ArrowDown: this.cols }[e.key];
    if (delta !== undefined && this.items.length) {
      e.preventDefault();
      const next = Math.max(0, Math.min(this.items.length - 1, (cur < 0 ? 0 : cur + delta)));
      this.selection.clear();
      this.selection.add(this.items[next][0]);
      this.lastClicked = next;
      this.scrollToIndex(next);
      this.render();
      this.onSelect();
    }
  }
}
