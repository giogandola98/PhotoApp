// UI theme: dark by default, choice saved in the webview.
import { getCurrentWindow } from "@tauri-apps/api/window";
import { h } from "./api";
import { t, type Key } from "./i18n";
import { noop } from "./util";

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
  // Temporary background set by the script in index.html: from here on CSS decides.
  document.documentElement.style.background = "";
  // The native title bar follows the theme too.
  getCurrentWindow().setTheme(th === "system" ? null : th).catch(noop);
}

media.addEventListener("change", () => {
  if (loadTheme() === "system") applyTheme("system");
});

export const THEMES: readonly Theme[] = ["dark", "light", "system"];

const THEME_KEYS: Record<Theme, Key> = { dark: "theme.dark", light: "theme.light", system: "theme.system" };
export const themeLabel = (th: Theme) => t(THEME_KEYS[th]);

/** Three tiles to choose the theme (used on the welcome screen). */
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
