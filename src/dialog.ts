// Finestre di dialogo nello stile dell'app (al posto di alert/confirm/prompt
// del browser, che nei webview di Tauri non sono garantiti su ogni sistema).
// Tutte passano da `custom()`: stessi tasti (Esc annulla, Invio conferma,
// Tab resta dentro la finestra) e il focus torna dov'era alla chiusura.
import { h } from "./api";
import { t } from "./i18n";

interface DialogButton<T> { label: string; value: T; primary?: boolean; danger?: boolean }

interface DialogSpec<T> {
  title: string;
  message?: string;
  /** Contenuto tra il messaggio e i pulsanti. */
  body?: (Node | null | false)[];
  /** Pulsanti in fondo (a destra), oppure elementi già pronti. */
  buttons: (DialogButton<T> | HTMLElement | null)[];
  /** Valore restituito con Esc o con un clic fuori dalla finestra. */
  cancel: T;
  /** Classe in più per la finestra (es. "wide"). */
  cls?: string;
  /** Invio fuori da un pulsante: valore da restituire (`undefined` = nulla). */
  enter?: () => T | undefined;
  /** Elemento che riceve il focus all'apertura (altrimenti il pulsante principale). */
  focus?: HTMLElement;
  /** Chiamata alla chiusura, prima di restituire il valore. */
  onClose?: () => void;
  /** Esc o clic fuori: `false` lascia la finestra aperta (es. durante
   * un'operazione, o per passare da un annullamento che va confermato). */
  escape?: () => boolean;
}

/** Finestre aperte, l'ultima sopra: solo quella risponde ai tasti. */
const stack: { box: HTMLElement; key: (e: KeyboardEvent) => void }[] = [];
/** Per gli id di titolo e messaggio di ogni finestra. */
let dialogSeq = 0;
document.addEventListener("keydown", (e) => stack[stack.length - 1]?.key(e), true);

const FOCUSABLE = "button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex='-1'])";

/**
 * Finestra modale generica. `spec` può essere una funzione che riceve
 * `close` per i pulsanti costruiti a mano.
 */
function custom<T>(spec: DialogSpec<T> | ((close: (v: T) => void) => DialogSpec<T>)): Promise<T> {
  return new Promise((resolve) => {
    const prev = document.activeElement as HTMLElement | null;
    let closed = false;
    const close = (v: T) => {
      if (closed) return;
      closed = true;
      const i = stack.indexOf(entry);
      if (i >= 0) stack.splice(i, 1);
      back.remove();
      s.onClose?.();
      prev?.focus?.();
      resolve(v);
    };
    const s = typeof spec === "function" ? spec(close) : spec;
    const buttons = s.buttons.map((b) => !b || b instanceof HTMLElement ? b
      : h("button", { class: `btn${b.primary ? " primary" : ""}${b.danger ? " danger" : ""}`, onclick: () => close(b.value) }, b.label));
    // Titolo e messaggio danno nome e descrizione alla finestra (lettori di schermo).
    const id = `dlg-${++dialogSeq}`;
    const box = h("div", { class: `dlg${s.cls ? ` ${s.cls}` : ""}`, role: "dialog", "aria-modal": "true", "aria-labelledby": `${id}-t`, "aria-describedby": s.message ? `${id}-m` : null },
      h("h3", { id: `${id}-t` }, s.title),
      s.message ? h("p", { class: "dlg-msg", id: `${id}-m` }, s.message) : null,
      ...(s.body ?? []),
      h("div", { class: "dlg-buttons" }, ...buttons),
    );
    const back = h("div", { class: "dlg-back" }, box);
    const dismiss = () => { if (s.escape?.() ?? true) close(s.cancel); };
    back.addEventListener("mousedown", (e) => { if (e.target === back) dismiss(); });
    const key = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement;
      if (e.key === "Escape") {
        e.stopPropagation(); e.preventDefault();
        dismiss();
      } else if (e.key === "Enter" && e.repeat && !(target.tagName === "TEXTAREA" || target.closest("[data-own-enter]"))) {
        // Invio tenuto premuto (es. dal pulsante che ha aperto la finestra)
        // non conferma né attiva il pulsante a fuoco, magari "Elimina". Nelle
        // aree di testo e nei campi che usano Invio da sé resta normale.
        e.stopPropagation(); e.preventDefault();
      } else if (e.key === "Enter" && !e.isComposing) {
        // Un pulsante con il focus si attiva da sé; nelle aree di testo Invio va a capo.
        // Un campo con `data-own-enter` (es. una ricerca) usa Invio da sé.
        if (box.contains(target) && (/^(BUTTON|TEXTAREA|SELECT)$/.test(target.tagName) || target.closest("[data-own-enter]"))) return;
        e.stopPropagation(); e.preventDefault();
        const v = s.enter?.();
        if (v !== undefined) close(v);
      } else if (e.key === "Tab") {
        // Il focus non esce dalla finestra.
        const list = [...box.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((el) => el.offsetParent !== null);
        if (!list.length) { e.preventDefault(); return; }
        const first = list[0], last = list[list.length - 1];
        if (!box.contains(target)) { e.preventDefault(); first.focus(); }
        else if (e.shiftKey && target === first) { e.preventDefault(); last.focus(); }
        else if (!e.shiftKey && target === last) { e.preventDefault(); first.focus(); }
      }
    };
    const entry = { box, key };
    stack.push(entry);
    document.body.append(back);
    const focus = s.focus ?? box.querySelector<HTMLElement>(".dlg-buttons .primary")
      ?? box.querySelector<HTMLElement>(".dlg-buttons .danger") ?? box.querySelector<HTMLElement>(".dlg-buttons button");
    focus?.focus();
  });
}

/** Messaggio, conferma o richiesta di testo. */
function show(o: { title: string; message?: string; input?: string; placeholder?: string; ok?: string; cancel?: boolean; danger?: boolean }): Promise<string | null> {
  const input = o.input !== undefined
    ? h("input", { class: "dlg-input", value: o.input, placeholder: o.placeholder ?? "", spellcheck: false })
    : null;
  const ok = () => (input ? input.value : "ok");
  const okBtn = h("button", { class: `btn ${o.danger ? "danger" : "primary"}` }, o.ok ?? t("common.ok"));
  const p = custom<string | null>((close) => {
    okBtn.addEventListener("click", () => close(ok()));
    return {
      title: o.title,
      message: o.message,
      body: [input],
      buttons: [o.cancel === false ? null : { label: t("common.cancel"), value: null }, okBtn],
      // Un messaggio informativo si chiude con Esc come con OK.
      cancel: o.cancel === false ? "ok" : null,
      enter: ok,
      focus: input ?? okBtn,
    };
  });
  input?.select();
  return p;
}

export const dialog = {
  custom,
  /** Scelta tra più pulsanti: restituisce l'indice premuto, o -1 (Esc). */
  choose: (title: string, message: string, buttons: { label: string; primary?: boolean; danger?: boolean }[]) =>
    custom<number>({ title, message, buttons: buttons.map((b, i) => ({ ...b, value: i })), cancel: -1 }),
  /** Messaggio informativo. */
  alert: (title: string, message?: string) => show({ title, message, cancel: false }).then(() => undefined),
  /** Conferma sì/no. */
  confirm: async (title: string, message?: string, ok?: string, danger = false) =>
    (await show({ title, message, ok, danger })) !== null,
  /** Richiesta di un testo; `null` se annullato. */
  prompt: (title: string, value = "", opts: { message?: string; placeholder?: string; ok?: string } = {}) =>
    show({ title, input: value, ...opts }),
};
