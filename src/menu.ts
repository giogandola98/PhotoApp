// Pop-up menus (context, Import, album…): only one at a time, closed by a
// click elsewhere, Esc or Tab. Focus enters the menu and, on close, returns
// to the element it came from (e.g. the grid).
// An item can open another menu (e.g. "Add to album" → album choice): it
// is "nested" if it opens right away, during the item's action.
import { h } from "./api";
import { dialog } from "./dialog";
import { errorText } from "./errors";
import { t } from "./i18n";

/** An item's action; if async, its error is shown to the user. */
export type MenuAction = () => void | Promise<unknown>;
export type MenuEntry = [string, MenuAction] | "-";

// Element that had focus before the menu; stays the same in the nested menu.
let opener: HTMLElement | null = null;
// True while an item's action runs synchronously: a menu opened after an
// `await` does not count as nested (current items open the nested menu
// right away).
let fromItem = false;

// Click elsewhere: focus returns to the previous element if it stayed in
// the menu or ended up on the document (on macOS a click on a button does
// not focus it; elsewhere a click on any area moves it to the document).
document.addEventListener("click", () => {
  const m = document.querySelector(".menu");
  const a = document.activeElement;
  closeMenu(!!m && (!a || a === document.body || m.contains(a)));
});

/**
 * After an item chosen with Enter, its repetition (key held down) reaches
 * nothing else (nested menu, dialog, button the menu came from) until the
 * key is released or the window loses focus (e.g. a system dialog opened
 * by the item).
 */
function swallowRepeats() {
  const key = (e: KeyboardEvent) => {
    if (e.repeat && (e.key === "Enter" || e.key === " ")) { e.preventDefault(); e.stopPropagation(); }
  };
  const off = () => {
    window.removeEventListener("keydown", key, true);
    window.removeEventListener("keyup", up, true);
    window.removeEventListener("blur", off);
  };
  const up = (e: KeyboardEvent) => { if (e.key === "Enter" || e.key === " ") off(); };
  window.addEventListener("keydown", key, true);
  window.addEventListener("keyup", up, true);
  window.addEventListener("blur", off);
}

document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && document.querySelector(".menu")) { e.stopPropagation(); closeMenu(true); }
}, true);

function closeMenu(restoreFocus: boolean) {
  const m = document.querySelector(".menu");
  if (!m) return;
  m.remove();
  if (restoreFocus && opener?.isConnected) opener.focus({ preventScroll: true });
  opener = null;
}

/** Keyboard in the menu: arrows, Home and End between items; Tab closes. */
// Enter pressed (not repeated) on an item: the following click comes from it.
// With Space the click arrives on release, when there is nothing left to stop.
let enterDown = false;

function onMenuKey(m: HTMLElement, e: KeyboardEvent) {
  enterDown = e.key === "Enter" && !e.repeat;
  // Enter or Space held down do not pass through to the nested menu or the
  // dialog an item opens (e.g. a delete confirmation).
  if (e.repeat && (e.key === "Enter" || e.key === " ")) { e.preventDefault(); return; }
  if (e.key === "Tab") { e.preventDefault(); closeMenu(true); return; }
  const items = [...m.querySelectorAll<HTMLElement>(".menu-item")];
  if (!items.length) return;
  const at = items.findIndex((i) => i === document.activeElement);
  let next: number;
  if (e.key === "ArrowDown") next = (at + 1) % items.length;
  else if (e.key === "ArrowUp") next = at <= 0 ? items.length - 1 : at - 1;
  else if (e.key === "Home") next = 0;
  else if (e.key === "End") next = items.length - 1;
  else return;
  e.preventDefault();
  items[next]?.focus();
}

/** Opens a menu at the click point, inside the window. */
export function menu(e: MouseEvent, entries: MenuEntry[]) {
  if (!fromItem) {
    closeMenu(false);
    const a = document.activeElement;
    opener = a instanceof HTMLElement && a !== document.body ? a : null;
  }
  // The nested menu opens at the same point, under the cursor: mouse clicks
  // are ignored for a moment, so a double click on the item that opens it
  // does not pick the item underneath by mistake (e.g. an album).
  const nested = fromItem;
  const ready = nested ? performance.now() + 350 : 0;
  const m = h("div", { class: "menu", role: "menu" });
  m.addEventListener("keydown", (ev) => onMenuKey(m, ev));
  // A click on the border or on a separator does not close the menu nor take
  // focus away from the item (arrows keep working).
  m.addEventListener("click", (ev) => ev.stopPropagation());
  m.addEventListener("mousedown", (ev) => ev.preventDefault());
  for (const en of entries) {
    if (en === "-") { m.append(h("div", { class: "menu-sep", role: "separator" })); continue; }
    const item = h("button", { class: "menu-item", role: "menuitem", tabindex: "-1", onclick: (ev: MouseEvent) => {
      // The click does not reach the document: it would close a nested menu at once.
      ev.stopPropagation();
      if (nested && ev.detail > 0 && performance.now() < ready) return;
      m.remove();
      if (ev.detail === 0 && enterDown) swallowRepeats();
      enterDown = false;
      // Focus returns at once to the previous element: a dialog opened by
      // the action remembers it and brings it back when it closes.
      if (opener?.isConnected) opener.focus({ preventScroll: true });
      fromItem = true;
      try {
        const r = en[1]();
        if (r instanceof Promise) r.catch((err: unknown) => void dialog.alert(t("common.opFailed"), errorText(err)));
      } finally {
        fromItem = false;
        if (!document.querySelector(".menu")) opener = null;
      }
    } }, en[0]);
    // The mouse also moves focus: only one item highlighted at a time.
    item.addEventListener("mouseenter", () => item.focus({ preventScroll: true }));
    m.append(item);
  }
  document.body.append(m);
  const r = m.getBoundingClientRect();
  m.style.left = `${Math.max(0, Math.min(e.clientX, innerWidth - r.width - 8))}px`;
  m.style.top = `${Math.max(0, Math.min(e.clientY, innerHeight - r.height - 8))}px`;
  m.querySelector<HTMLElement>(".menu-item")?.focus({ preventScroll: true });
}
