// Internal dragging (photos to an album, album into a folder, reordering)
// with pointer events: HTML5 drag & drop is not reliable in webviews
// (on Windows Tauri intercepts it for files dragged in from outside).
import { h } from "./api";

interface DragData { kind: "photos" | "album"; ids: number[] }

interface DropTarget {
  /** The pointer is over `hit` (inside the target): true if the drop is accepted. */
  over(d: DragData, e: PointerEvent, hit: Element): boolean;
  leave(): void;
  drop(d: DragData, e: PointerEvent, hit: Element): void;
}

const targets = new WeakMap<Element, DropTarget>();

/** Registers a target: it receives the drag when the pointer is over `el` (or inside). */
export function dropTarget(el: HTMLElement, t: DropTarget) {
  el.dataset.drop = "";
  targets.set(el, t);
}

/** Distance in px beyond which a click becomes a drag. */
const THRESHOLD = 6;
/** Band near the edges of a scrollable area that scrolls it. */
const EDGE = 40;

/**
 * To be called on pointerdown of a draggable element. The drag starts only
 * after a few pixels of movement; `start` says what is dragged (or `null`
 * to not drag) and the label that follows the pointer.
 */
export function beginDrag(down: PointerEvent, start: () => { data: DragData; label: string } | null) {
  if (down.button !== 0) return;
  const sx = down.clientX, sy = down.clientY;
  let data: DragData | null = null;
  let ghost: HTMLElement | null = null;
  let cur: { el: Element; t: DropTarget } | null = null;
  let accepted = false;
  let last: PointerEvent = down;
  let raf = 0;

  const scrollLoop = () => {
    raf = 0;
    if (!data) return;
    // Scrollable area under the pointer: it scrolls while staying on the edge.
    const hit = document.elementFromPoint(last.clientX, last.clientY);
    const area = hit?.closest<HTMLElement>(".grid, .nav-scroll");
    if (area) {
      const r = area.getBoundingClientRect();
      const dy = last.clientY < r.top + EDGE ? -12 : last.clientY > r.bottom - EDGE ? 12 : 0;
      if (dy) { area.scrollTop += dy; raf = requestAnimationFrame(scrollLoop); }
    }
  };

  const leave = () => { cur?.t.leave(); cur = null; accepted = false; };

  const move = (e: PointerEvent) => {
    last = e;
    if (!data) {
      if (Math.hypot(e.clientX - sx, e.clientY - sy) < THRESHOLD) return;
      const s = start();
      if (!s) { end(); return; }
      data = s.data;
      ghost = h("div", { class: "drag-ghost" }, s.label);
      document.body.append(ghost);
      document.body.classList.add("dragging");
      getSelection()?.removeAllRanges();
    }
    ghost!.style.transform = `translate(${e.clientX + 12}px, ${e.clientY + 12}px)`;
    const hit = document.elementFromPoint(e.clientX, e.clientY);
    const el = hit?.closest("[data-drop]") ?? null;
    if (cur && cur.el !== el) leave();
    const t = el ? targets.get(el) : undefined;
    if (el && t && hit) {
      cur = { el, t };
      accepted = t.over(data, e, hit);
    }
    document.body.classList.toggle("drop-ok", accepted);
    if (!raf) raf = requestAnimationFrame(scrollLoop);
  };

  const up = (e: PointerEvent) => {
    if (data && cur && accepted) {
      const hit = document.elementFromPoint(e.clientX, e.clientY);
      const { t } = cur;
      const d = data;
      leave();
      if (hit) t.drop(d, e, hit);
    }
    end();
  };

  const key = (e: KeyboardEvent) => {
    if (e.key === "Escape" && data) { e.stopPropagation(); e.preventDefault(); end(); }
  };

  function end() {
    window.removeEventListener("pointermove", move, true);
    window.removeEventListener("pointerup", up, true);
    window.removeEventListener("pointercancel", end, true);
    window.removeEventListener("keydown", key, true);
    cancelAnimationFrame(raf);
    leave();
    if (data) {
      // The click that follows the drop must not open or select anything.
      const swallow = (ev: Event) => { ev.stopPropagation(); ev.preventDefault(); };
      window.addEventListener("click", swallow, { capture: true, once: true });
      setTimeout(() => window.removeEventListener("click", swallow, true), 0);
    }
    data = null;
    ghost?.remove();
    document.body.classList.remove("dragging", "drop-ok");
  }

  window.addEventListener("pointermove", move, true);
  window.addEventListener("pointerup", up, true);
  window.addEventListener("pointercancel", end, true);
  window.addEventListener("keydown", key, true);
}
