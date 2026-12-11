// Tema dell'interfaccia: scuro di default, scelta salvata nel webview.
import { getCurrentWindow } from "@tauri-apps/api/window";
import { h } from "./api";
import { t, type Key } from "./i18n";

export type Theme = "dark" | "light" | "system";
const KEY = "photoapp.theme";

export function loadTheme(): Theme {
  const v = localStorage.getItem(KEY);
  return v === "light" || v === "system" ? v : "dark";
}

const media = matchMedia("(prefers-color-scheme: light)");

export function applyTheme(th: Theme) {
  localStorage.setItem(KEY, th);
  const light = th === "light" || (th === "system" && media.matches);
  document.documentElement.dataset.theme = light ? "light" : "dark";
  // Sfondo provvisorio messo dallo script in index.html: da qui in poi decide il CSS.
  document.documentElement.style.background = "";
  // Anche la barra del titolo nativa segue il tema.
  getCurrentWindow().setTheme(th === "system" ? null : th).catch(() => {});
}

media.addEventListener("change", () => {
  if (loadTheme() === "system") applyTheme("system");
});

export const THEMES: readonly Theme[] = ["dark", "light", "system"];

const THEME_KEYS: Record<Theme, Key> = { dark: "theme.dark", light: "theme.light", system: "theme.system" };
export const themeLabel = (th: Theme) => t(THEME_KEYS[th]);

/** Tre riquadri per scegliere il tema (usati nella schermata di benvenuto). */
export function themePicker(): HTMLElement {
  const wrap = h("div", { class: "theme-pick" });
  const render = () => {
    const cur = loadTheme();
    wrap.replaceChildren(
      ...THEMES.map((th) =>
        h("button", { class: `theme-opt${cur === th ? " on" : ""}`, "aria-pressed": String(cur === th), onclick: () => { applyTheme(th); render(); } },
          h("span", { class: `theme-swatch ${th}` }, h("i")), themeLabel(th))),
    );
  };
  render();
  return wrap;
}
