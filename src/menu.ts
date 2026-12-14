// Menu a comparsa (contestuale, Importa, album…): uno solo alla volta,
// si chiude con un clic altrove o con Esc.
import { h } from "./api";

export type MenuEntry = [string, () => void] | "-";

// Elemento che aveva il fuoco prima del menu: con Esc il fuoco torna lì.
// Resta lo stesso quando una voce apre un altro menu (es. scelta dell'album).
let opener: HTMLElement | null = null;
// Vero mentre gira l'azione di una voce: un menu aperto ora è annidato.
let fromItem = false;

document.addEventListener("click", () => closeMenu(false));
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && document.querySelector(".menu")) { e.stopPropagation(); closeMenu(true); }
}, true);

function closeMenu(restoreFocus: boolean) {
  const m = document.querySelector(".menu");
  if (!m) return;
  m.remove();
  if (restoreFocus && opener?.isConnected) opener.focus();
  opener = null;
}

/** Frecce, Inizio e Fine spostano il fuoco tra le voci. */
function onMenuKey(m: HTMLElement, e: KeyboardEvent) {
  const items = [...m.querySelectorAll<HTMLElement>(".menu-item")];
  if (!items.length) return;
  const at = items.indexOf(document.activeElement as HTMLElement);
  let next: number;
  if (e.key === "ArrowDown") next = (at + 1) % items.length;
  else if (e.key === "ArrowUp") next = at <= 0 ? items.length - 1 : at - 1;
  else if (e.key === "Home") next = 0;
  else if (e.key === "End") next = items.length - 1;
  else return;
  e.preventDefault();
  items[next].focus();
}

/** Apre un menu nel punto del clic, dentro la finestra. */
export function menu(e: MouseEvent, entries: MenuEntry[]) {
  if (!fromItem) {
    closeMenu(false);
    const a = document.activeElement;
    opener = a instanceof HTMLElement && a !== document.body ? a : null;
  }
  // Un menu annidato si apre nello stesso punto, sotto il cursore: per un
  // attimo i clic si ignorano, così un doppio clic sulla voce che lo apre non
  // sceglie per sbaglio la voce sottostante (es. un album non voluto).
  const nested = fromItem;
  const ready = nested ? performance.now() + 350 : 0;
  const m = h("div", { class: "menu", role: "menu" });
  m.addEventListener("keydown", (ev) => onMenuKey(m, ev));
  for (const en of entries) {
    if (en === "-") { m.append(h("div", { class: "menu-sep", role: "separator" })); continue; }
    // Il clic su una voce non arriva al documento: altrimenti un menu aperto
    // dalla voce stessa (es. "Aggiungi ad album" → scelta dell'album) verrebbe
    // chiuso subito dal gestore che chiude i menu al clic altrove.
    m.append(h("button", { class: "menu-item", role: "menuitem", onclick: (ev: MouseEvent) => {
      ev.stopPropagation();
      if (nested && performance.now() < ready) return;
      m.remove();
      fromItem = true;
      try { en[1](); } finally { fromItem = false; }
      // Nessun menu annidato: il fuoco torna all'elemento di prima (es. la
      // griglia, per continuare da tastiera), se l'azione non l'ha già
      // portato altrove (es. un dialogo).
      if (!document.querySelector(".menu")) {
        const active = document.activeElement;
        if ((!active || active === document.body) && opener?.isConnected) opener.focus({ preventScroll: true });
        opener = null;
      }
    } }, en[0]));
  }
  document.body.append(m);
  const r = m.getBoundingClientRect();
  m.style.left = `${Math.min(e.clientX, innerWidth - r.width - 8)}px`;
  m.style.top = `${Math.min(e.clientY, innerHeight - r.height - 8)}px`;
  // Il fuoco entra nel menu, così si usa anche da tastiera.
  m.querySelector<HTMLElement>(".menu-item")?.focus({ preventScroll: true });
}
