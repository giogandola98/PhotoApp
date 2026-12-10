// Localizzazione dell'interfaccia: la lingua segue quella del sistema
// (comando `app_lang`), con l'inglese come ripiego per le chiavi mancanti.
import { invoke } from "@tauri-apps/api/core";
import { en, type Dict, type Key } from "./locales/en";

export type { Key };
const LANGS = ["en", "it", "fr", "de", "es", "pt", "uk", "ru"] as const;
type Lang = (typeof LANGS)[number];

// Solo l'inglese (ripiego) è nel pacchetto principale: le altre lingue si
// caricano a parte, una sola per avvio.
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

/** Lingua attiva dei testi. */
export let lang: Lang = "en";
/** Locale per Intl (date e numeri): include la regione del sistema se coincide con la lingua. */
export let locale = "en";

let plural = new Intl.PluralRules("en");
let num = new Intl.NumberFormat("en");

function normalize(s: string | null | undefined): Lang | null {
  const base = (s ?? "").toLowerCase().split(/[-_]/)[0];
  return (LANGS as readonly string[]).includes(base) ? (base as Lang) : null;
}

/** Da chiamare prima del primo rendering. */
export async function initLang(): Promise<void> {
  let l: Lang | null = null;
  try {
    l = normalize(await invoke<string>("app_lang"));
  } catch {
    // Fuori da Tauri (browser) o comando non disponibile.
  }
  l ??= normalize(navigator.language) ?? "en";
  if (l !== "en") {
    try {
      dict = await LOADERS[l]();
    } catch {
      l = "en"; // file della lingua non caricabile: meglio l'inglese che niente
    }
  }
  lang = l;
  const nav = navigator.language || "";
  // La regione del sistema (es. de-CH, pt-BR) si usa solo se è della stessa lingua.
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
 * Testo tradotto. `{nome}` viene sostituito dal parametro omonimo (i numeri
 * con i separatori della lingua); per i plurali conta il parametro `count`.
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
