// Small form controls shared by the dialogs (same markup everywhere, so
// styles and accessibility stay consistent).
import { h } from "./api";

/** Checkbox; extra attributes (e.g. `checked`, `data-action`) go on the input. */
export function checkbox(attrs: Record<string, unknown> = {}): HTMLInputElement {
  return h("input", { type: "checkbox", ...attrs });
}

/** A checkbox with its text, clickable as a whole. */
export function checkLabel(input: HTMLInputElement, label: string): HTMLLabelElement {
  return h("label", { class: "check" }, input, label);
}

/** Dialog drop-down list of `[value, label]` pairs, with `value` selected. */
export function selectField<T extends string>(options: readonly (readonly [T, string])[], value?: T): HTMLSelectElement {
  return h("select", { class: "dlg-input" }, ...options.map(([v, l]) => h("option", { value: v, selected: v === value }, l)));
}

/** Dialog password field; `autocomplete` says whether it is new or current, or `off` (no hint). */
export function passwordInput(autocomplete: "new-password" | "current-password" | "off"): HTMLInputElement {
  return h("input", { class: "dlg-input", type: "password", autocomplete, spellcheck: false });
}
