// Menu a comparsa (contestuale, Importa, album…): uno solo alla volta, si
// chiude con un clic altrove, con Esc o con Tab. Il fuoco entra nel menu e,
// alla chiusura, torna all'elemento da cui era partito (es. la griglia).
// Una voce può aprire un altro menu (es. "Aggiungi ad album" → scelta
// dell'album): è "annidato" se si apre subito, durante l'azione della voce.
import { h } from "./api";
import { dialog } from "./dialog";
import { errorText } from "./errors";
import { t } from "./i18n";

/** Azione di una voce; se è asincrona, un suo errore si mostra all'utente. */
export type MenuAction = () => void | Promise<unknown>;
export type MenuEntry = [string, MenuAction] | "-";

// Elemento che aveva il fuoco prima del menu; resta lo stesso nel menu annidato.
let opener: HTMLElement | null = null;
// Vero mentre gira, in modo sincrono, l'azione di una voce: un menu aperto
// dopo un `await` non conta come annidato (le voci attuali aprono il menu
// annidato subito).
let fromItem = false;

// Clic altrove: il fuoco torna all'elemento di prima se è rimasto nel menu
// o è finito sul documento (su macOS un clic su un pulsante non gli dà il
// fuoco; altrove un clic su un'area qualsiasi lo porta al documento).
document.addEventListener("click", () => {
  const m = document.querySelector(".menu");
  const a = document.activeElement;
  closeMenu(!!m && (!a || a === document.body || m.contains(a)));
});

/**
 * Dopo una voce scelta con Invio, la sua ripetizione (tasto tenuto premuto)
 * non arriva a nient'altro (menu annidato, dialogo, pulsante da cui era
 * partito il menu) finché il tasto non si rilascia o la finestra non perde
 * il fuoco (es. una finestra di sistema aperta dalla voce).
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

/** Tastiera nel menu: frecce, Inizio e Fine tra le voci; Tab chiude. */
// Invio premuto (non ripetuto) su una voce: il clic che segue viene da lì.
// Con Spazio il clic arriva al rilascio, quando non c'è più niente da fermare.
let enterDown = false;

function onMenuKey(m: HTMLElement, e: KeyboardEvent) {
  enterDown = e.key === "Enter" && !e.repeat;
  // Invio o Spazio tenuti premuti non attraversano il menu annidato o il
  // dialogo che una voce apre (es. una conferma di eliminazione).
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

/** Apre un menu nel punto del clic, dentro la finestra. */
export function menu(e: MouseEvent, entries: MenuEntry[]) {
  if (!fromItem) {
    closeMenu(false);
    const a = document.activeElement;
    opener = a instanceof HTMLElement && a !== document.body ? a : null;
  }
  // Il menu annidato si apre nello stesso punto, sotto il cursore: per un
  // attimo i clic del mouse si ignorano, così un doppio clic sulla voce che
  // lo apre non sceglie per sbaglio la voce sottostante (es. un album).
  const nested = fromItem;
  const ready = nested ? performance.now() + 350 : 0;
  const m = h("div", { class: "menu", role: "menu" });
  m.addEventListener("keydown", (ev) => onMenuKey(m, ev));
  // Un clic sul bordo o su un separatore non chiude il menu e non toglie il
  // fuoco alla voce (le frecce continuano a funzionare).
  m.addEventListener("click", (ev) => ev.stopPropagation());
  m.addEventListener("mousedown", (ev) => ev.preventDefault());
  for (const en of entries) {
    if (en === "-") { m.append(h("div", { class: "menu-sep", role: "separator" })); continue; }
    const item = h("button", { class: "menu-item", role: "menuitem", tabindex: "-1", onclick: (ev: MouseEvent) => {
      // Il clic non arriva al documento: chiuderebbe subito un menu annidato.
      ev.stopPropagation();
      if (nested && ev.detail > 0 && performance.now() < ready) return;
      m.remove();
      if (ev.detail === 0 && enterDown) swallowRepeats();
      enterDown = false;
      // Il fuoco torna subito all'elemento di prima: un dialogo aperto
      // dall'azione lo ricorda e ce lo riporta quando si chiude.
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
    // Il mouse sposta anche il fuoco: una sola voce evidenziata alla volta.
    item.addEventListener("mouseenter", () => item.focus({ preventScroll: true }));
    m.append(item);
  }
  document.body.append(m);
  const r = m.getBoundingClientRect();
  m.style.left = `${Math.max(0, Math.min(e.clientX, innerWidth - r.width - 8))}px`;
  m.style.top = `${Math.max(0, Math.min(e.clientY, innerHeight - r.height - 8))}px`;
  m.querySelector<HTMLElement>(".menu-item")?.focus({ preventScroll: true });
}
