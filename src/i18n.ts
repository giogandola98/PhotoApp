// UI localization: the language follows the system's (`app_lang` command),
// with English as fallback for missing keys.
import { invoke } from "@tauri-apps/api/core";
import { en, type Dict, type Key } from "./locales/en";

export type { Key };
const LANGS = ["en", "it", "fr", "de", "es", "pt", "uk", "ru"] as const;
type Lang = (typeof LANGS)[number];

// Only English (the fallback) is in the main bundle: the other languages
// load separately, only one per launch.
const LOADERS: Record<Exclude<Lang, "en">, () => Promise<Dict>> = {
  it: () => import("./locales/it").then((m) => m.it),
  fr: () => import("./locales/fr").then((m) => m.fr),
  de: () => import("./locales/de").then((m) => m.de),
  es: () => import("./locales/es").then((m) => m.es),
  pt: () => import("./locales/pt").then((m) => m.pt),
  uk: () => import("./locales/uk").then((m) => m.uk),
  ru: () => import("./locales/ru").then((m) => m.ru),
};
let dict: Dict = en;

/** Active text language. */
export let lang: Lang = "en";
/** Locale for Intl (dates and numbers): includes the system region if it matches the language. */
export let locale = "en";

let plural = new Intl.PluralRules("en");
let num = new Intl.NumberFormat("en");

function normalize(s: string | null | undefined): Lang | null {
  const base = (s ?? "").toLowerCase().split(/[-_]/)[0];
  return (LANGS as readonly string[]).includes(base) ? (base as Lang) : null;
}

/** To be called before the first render. */
export async function initLang(): Promise<void> {
  let l: Lang | null = null;
  try {
    l = normalize(await invoke<string>("app_lang"));
  } catch {
    // Outside Tauri (browser) or command not available.
  }
  l ??= normalize(navigator.language) ?? "en";
  if (l !== "en") {
    try {
      dict = await LOADERS[l]();
    } catch {
      l = "en"; // language file cannot be loaded: English is better than nothing
    }
  }
  lang = l;
  const nav = navigator.language || "";
  // The system region (e.g. de-CH, pt-BR) is used only if it is of the same language.
  locale = nav.toLowerCase().startsWith(`${l}-`) ? nav : l === "pt" ? "pt-BR" : l;
  try {
    plural = new Intl.PluralRules(locale);
    num = new Intl.NumberFormat(locale);
  } catch {
    locale = l;
    plural = new Intl.PluralRules(locale);
    num = new Intl.NumberFormat(locale);
  }
  document.documentElement.lang = l;
}

/**
 * Translated text. `{name}` is replaced by the parameter of the same name
 * (numbers with the language's separators); plurals use the `count` parameter.
 */
export function t(key: Key, params?: Record<string, string | number>): string {
  const m = dict[key] ?? en[key];
  let s: string;
  if (typeof m === "string") s = m;
  else {
    const forms = m as Partial<Record<Intl.LDMLPluralRule, string>> & { other: string };
    s = forms[plural.select(Number(params?.count ?? 0))] ?? forms.other;
  }
  if (!params) return s;
  return s.replace(/\{(\w+)\}/g, (all, k: string) => {
    const v = params[k];
    return v === undefined ? all : typeof v === "number" ? num.format(v) : v;
  });
}
