// Dialogs in the app's style (instead of the browser's alert/confirm/prompt,
// which are not guaranteed on every system in Tauri webviews).
// All go through `custom()`: same keys (Esc cancels, Enter confirms,
// Tab stays inside the dialog) and focus returns where it was on close.
import { h } from "./api";
import { errorText } from "./errors";
import { t } from "./i18n";

interface DialogButton<T> { label: string; value: T; primary?: boolean; danger?: boolean }

interface DialogSpec<T> {
  title: string;
  message?: string;
  /** Content between the message and the buttons. */
  body?: (Node | null | false)[];
  /** Buttons at the bottom (right), or ready-made elements. */
  buttons: (DialogButton<T> | HTMLElement | null)[];
  /** Value returned on Esc or on a click outside the dialog. */
  cancel: T;
  /** Extra class for the dialog (e.g. "wide"). */
  cls?: string;
  /** Enter outside a button: value to return (`undefined` = nothing). */
  enter?: () => T | undefined;
  /** Element that gets focus on open (otherwise the primary button). */
  focus?: HTMLElement;
  /** Called on close, before returning the value. */
  onClose?: () => void;
  /** Esc or click outside: `false` keeps the dialog open (e.g. during an
   * operation, or to go through a cancellation that must be confirmed). */
  escape?: () => boolean;
}

/** Open dialogs, the last one on top: only that one responds to keys. */
const stack: { box: HTMLElement; key: (e: KeyboardEvent) => void }[] = [];
/** For the title and message ids of each dialog. */
let dialogSeq = 0;
document.addEventListener("keydown", (e) => stack[stack.length - 1]?.key(e), true);

const FOCUSABLE = "button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex='-1'])";

/**
 * Generic modal dialog. `spec` can be a function that receives `close`
 * for hand-built buttons.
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
    // Title and message give the dialog its name and description (screen readers).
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
        // Enter held down (e.g. from the button that opened the dialog) does
        // not confirm nor activate the focused button, maybe "Delete". In text
        // areas and in fields that handle Enter themselves it stays normal.
        e.stopPropagation(); e.preventDefault();
      } else if (e.key === "Enter" && !e.isComposing) {
        // A focused button activates itself; in text areas Enter inserts a newline.
        // A field with `data-own-enter` (e.g. a search) handles Enter itself.
        if (box.contains(target) && (/^(BUTTON|TEXTAREA|SELECT)$/.test(target.tagName) || target.closest("[data-own-enter]"))) return;
        e.stopPropagation(); e.preventDefault();
        const v = s.enter?.();
        if (v !== undefined) close(v);
      } else if (e.key === "Tab") {
        // Focus does not leave the dialog.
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

/** Message, confirmation or text request. */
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
      // An informational message closes with Esc as with OK.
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
  /** Is a dialog open? (Global shortcuts stay off while one is.) */
  isOpen: () => stack.length > 0,
  /** Choice among several buttons: returns the pressed index, or -1 (Esc). */
  choose: (title: string, message: string, buttons: { label: string; primary?: boolean; danger?: boolean }[]) =>
    custom<number>({ title, message, buttons: buttons.map((b, i) => ({ ...b, value: i })), cancel: -1 }),
  /** Informational message. */
  alert: (title: string, message?: string) => show({ title, message, cancel: false }).then(() => undefined),
  /** Reports a failed operation: `title` and the error's text (without its code). */
  fail: (title: string, e: unknown) => dialog.alert(title, errorText(e)),
  /** Yes/no confirmation. */
  confirm: async (title: string, message?: string, ok?: string, danger = false) =>
    (await show({ title, message, ok, danger })) !== null,
  /** Asks for a text; `null` if cancelled. */
  prompt: (title: string, value = "", opts: { message?: string; placeholder?: string; ok?: string } = {}) =>
    show({ title, input: value, ...opts }),
};
