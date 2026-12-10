#!/usr/bin/env node
// Controllo delle traduzioni (src/locales/*.ts) rispetto all'inglese:
// chiavi mancanti o in più, segnaposto {nome} diversi, forme plurali
// mancanti per le regole della lingua. Esce con codice 1 se trova errori.
//   npm run check:i18n
import { readFileSync, readdirSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const dir = join(dirname(fileURLToPath(import.meta.url)), "..", "src", "locales");
/** Locale Intl di ogni file (per le regole dei plurali). */
const INTL = { pt: "pt-BR" };

/** Il file è un oggetto letterale TypeScript: se ne estrae l'oggetto e lo si valuta. */
function load(file) {
  const src = readFileSync(join(dir, file), "utf8");
  const start = src.indexOf("{", src.indexOf("export const"));
  // Fine dell'oggetto: la graffa a inizio riga ("};" o "} as const …").
  const end = src.slice(start).search(/\n\}(?:;| as const)/) + start + 1;
  return new Function(`return (${src.slice(start, end + 1)});`)();
}

const placeholders = (s) => new Set([...s.matchAll(/\{(\w+)\}/g)].map((m) => m[1]));
const forms = (m) => (typeof m === "string" ? { other: m } : m);
const allPlaceholders = (m) => new Set(Object.values(forms(m)).flatMap((s) => [...placeholders(s)]));

const en = load("en.ts");
const errors = [];
const warnings = [];
const files = readdirSync(dir).filter((f) => f.endsWith(".ts") && f !== "en.ts").sort();

for (const file of ["en.ts", ...files]) {
  const lang = file.replace(/\.ts$/, "");
  const dict = file === "en.ts" ? en : load(file);
  const err = (k, msg) => errors.push(`${lang}: ${k}: ${msg}`);
  // Categorie che servono davvero per dei conteggi (interi): "many" in
  // francese, spagnolo, ecc. vale solo per i milioni esatti e ripiega su "other".
  const rules = new Intl.PluralRules(INTL[lang] ?? lang);
  const cats = [...new Set(Array.from({ length: 10001 }, (_, n) => rules.select(n)))];
  for (const k of Object.keys(en)) if (!(k in dict)) err(k, "missing");
  for (const k of Object.keys(dict)) if (!(k in en)) err(k, "not in en.ts");
  for (const [k, m] of Object.entries(dict)) {
    if (!(k in en)) continue;
    const want = allPlaceholders(en[k]);
    for (const [cat, s] of Object.entries(forms(m))) {
      if (typeof s !== "string") { err(k, `form "${cat}" is not a string`); continue; }
      for (const p of placeholders(s)) if (!want.has(p)) err(k, `unknown placeholder {${p}} in "${cat}"`);
    }
    // La forma "other" (o il testo semplice) deve avere tutti i segnaposto.
    const other = placeholders(forms(m).other ?? "");
    for (const p of want) if (!other.has(p)) err(k, `"other" lacks {${p}}`);
    if (typeof m === "object") {
      for (const c of cats) if (!(c in m)) err(k, `missing plural form "${c}"`);
      for (const c of Object.keys(m)) if (!rules.resolvedOptions().pluralCategories.includes(c)) warnings.push(`${lang}: ${k}: plural form "${c}" is never used in ${lang}`);
    }
  }
}

for (const w of warnings) console.warn(`warning: ${w}`);
for (const e of errors) console.error(`error: ${e}`);
console.log(`${files.length + 1} locales, ${Object.keys(en).length} keys: ${errors.length} errors, ${warnings.length} warnings`);
process.exit(errors.length ? 1 : 0);
