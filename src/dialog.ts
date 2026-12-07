// Finestre di dialogo nello stile dell'app (al posto di alert/confirm/prompt
// del browser, che nei webview di Tauri non sono garantiti su ogni sistema).
import { h } from "./api";

interface Opts {
  title: string;
  message?: string;
  input?: string;          // presente => campo di testo
  placeholder?: string;
  ok?: string;
  cancel?: string | null;  // null => nessun pulsante Annulla
  danger?: boolean;
}

function show(o: Opts): Promise<string | null> {
  return new Promise((resolve) => {
    const prev = document.activeElement as HTMLElement | null;
    const input = o.input !== undefined
      ? h("input", { class: "dlg-input", value: o.input, placeholder: o.placeholder ?? "", spellcheck: false })
      : null;
    const done = (v: string | null) => {
      back.remove();
      document.removeEventListener("keydown", onKey, true);
      prev?.focus();
      resolve(v);
    };
    const okBtn = h("button", { class: `btn ${o.danger ? "danger" : "primary"}`, onclick: () => done(input ? input.value : "ok") }, o.ok ?? "OK");
    const buttons = h("div", { class: "dlg-buttons" });
    if (o.cancel !== null) buttons.append(h("button", { class: "btn", onclick: () => done(null) }, o.cancel ?? "Annulla"));
    buttons.append(okBtn);
    const box = h("div", { class: "dlg", role: "dialog" },
      h("h3", {}, o.title),
      o.message ? h("p", { class: "dlg-msg" }, o.message) : null,
      input,
      buttons,
    );
    const back = h("div", { class: "dlg-back" }, box);
    back.addEventListener("mousedown", (e) => { if (e.target === back && o.cancel !== null) done(null); });
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") { e.stopPropagation(); e.preventDefault(); done(o.cancel === null ? "ok" : null); }
      else if (e.key === "Enter") {
        // Su un pulsante con il focus, Invio attiva quel pulsante (es. Annulla).
        if ((e.target as HTMLElement).tagName === "BUTTON" && box.contains(e.target as Node)) return;
        e.stopPropagation(); e.preventDefault(); okBtn.click();
      }
    };
    document.addEventListener("keydown", onKey, true);
    document.body.append(back);
    (input ?? okBtn).focus();
    input?.select();
  });
}

/** Scelta tra più pulsanti: restituisce l'indice premuto, o -1 (Esc). */
function choose(title: string, message: string, buttons: { label: string; primary?: boolean; danger?: boolean }[]): Promise<number> {
  return new Promise((resolve) => {
    const prev = document.activeElement as HTMLElement | null;
    const done = (i: number) => { back.remove(); document.removeEventListener("keydown", onKey, true); prev?.focus(); resolve(i); };
    const row = h("div", { class: "dlg-buttons" },
      ...buttons.map((b, i) => h("button", { class: `btn${b.primary ? " primary" : ""}${b.danger ? " danger" : ""}`, onclick: () => done(i) }, b.label)));
    const back = h("div", { class: "dlg-back" }, h("div", { class: "dlg", role: "dialog" }, h("h3", {}, title), h("p", { class: "dlg-msg" }, message), row));
    const onKey = (e: KeyboardEvent) => { if (e.key === "Escape") { e.stopPropagation(); e.preventDefault(); done(-1); } };
    document.addEventListener("keydown", onKey, true);
    document.body.append(back);
    (row.querySelector(".primary") as HTMLElement | null)?.focus();
  });
}

export const dialog = {
  choose,
  /** Messaggio informativo. */
  alert: (title: string, message?: string) => show({ title, message, cancel: null }).then(() => undefined),
  /** Conferma sì/no. */
  confirm: async (title: string, message?: string, ok = "OK", danger = false) =>
    (await show({ title, message, ok, danger })) !== null,
  /** Richiesta di un testo; `null` se annullato. */
  prompt: (title: string, value = "", opts: { message?: string; placeholder?: string; ok?: string } = {}) =>
    show({ title, input: value, ...opts }),
};
