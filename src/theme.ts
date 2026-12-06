// Tema dell'interfaccia: scuro di default, scelta salvata nel webview.
import { getCurrentWindow } from "@tauri-apps/api/window";
import { h } from "./api";

export type Theme = "dark" | "light" | "system";
const KEY = "photoapp.theme";

export function loadTheme(): Theme {
  const v = localStorage.getItem(KEY);
  return v === "light" || v === "system" ? v : "dark";
}

const media = matchMedia("(prefers-color-scheme: light)");

export function applyTheme(t: Theme) {
  localStorage.setItem(KEY, t);
  const light = t === "light" || (t === "system" && media.matches);
  document.documentElement.dataset.theme = light ? "light" : "dark";
  // Anche la barra del titolo nativa segue il tema.
  getCurrentWindow().setTheme(t === "system" ? null : t).catch(() => {});
}

media.addEventListener("change", () => {
  if (loadTheme() === "system") applyTheme("system");
});

export const THEMES: readonly Theme[] = ["dark", "light", "system"];

export const THEME_LABELS: Record<Theme, string> = { dark: "Scuro", light: "Chiaro", system: "Automatico" };

/** Tre riquadri per scegliere il tema (usati nella schermata di benvenuto). */
export function themePicker(): HTMLElement {
  const wrap = h("div", { class: "theme-pick" });
  const render = () => {
    const cur = loadTheme();
    wrap.replaceChildren(
      ...THEMES.map((t) =>
        h("button", { class: `theme-opt${cur === t ? " on" : ""}`, onclick: () => { applyTheme(t); render(); } },
          h("span", { class: `theme-swatch ${t}` }, h("i")), THEME_LABELS[t])),
    );
  };
  render();
  return wrap;
}
