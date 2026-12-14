// Menu a comparsa (contestuale, Importa, album…): uno solo alla volta,
// si chiude con un clic altrove o con Esc.
import { h } from "./api";

export type MenuEntry = [string, () => void] | "-";

document.addEventListener("click", () => closeMenu());
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && document.querySelector(".menu")) { e.stopPropagation(); closeMenu(); }
}, true);

function closeMenu() {
  document.querySelector(".menu")?.remove();
}

/** Apre un menu nel punto del clic, dentro la finestra. */
export function menu(e: MouseEvent, entries: MenuEntry[]) {
  closeMenu();
  const m = h("div", { class: "menu" });
  for (const en of entries) {
    if (en === "-") { m.append(h("div", { class: "menu-sep" })); continue; }
    // Il clic su una voce non arriva al documento: altrimenti un menu aperto
    // dalla voce stessa (es. "Aggiungi ad album" → scelta dell'album) verrebbe
    // chiuso subito dal gestore che chiude i menu al clic altrove.
    m.append(h("button", { class: "menu-item", onclick: (ev: MouseEvent) => { ev.stopPropagation(); m.remove(); en[1](); } }, en[0]));
  }
  document.body.append(m);
  const r = m.getBoundingClientRect();
  m.style.left = `${Math.min(e.clientX, innerWidth - r.width - 8)}px`;
  m.style.top = `${Math.min(e.clientY, innerHeight - r.height - 8)}px`;
}
