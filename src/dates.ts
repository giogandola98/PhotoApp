// Richiesta di una data, o di uno spostamento di date, con verifica dell'input.
import { fmtInputDate, parseInputDate } from "./api";
import { dialog } from "./dialog";
import { t, lang } from "./i18n";

/** Unità valide in ogni lingua (giorni: g it, d en/es/pt, j fr, t de). */
const UNITS: Record<string, number> = {
  d: 86400, g: 86400, j: 86400, t: 86400,
  h: 3600,
  m: 60, min: 60,
  s: 1, sec: 1,
};
/** Unità in cirillico: "г" e "год" sono ore in ucraino ma anni in russo. */
const UNITS_UK: Record<string, number> = { "д": 86400, "дн": 86400, "г": 3600, "год": 3600, "хв": 60, "с": 1, "сек": 1 };
const UNITS_RU: Record<string, number> = { "д": 86400, "дн": 86400, "ч": 3600, "м": 60, "мин": 60, "с": 1, "сек": 1 };

/**
 * Spostamento in secondi da un testo come "+1h", "-30m", "-1d 3h" (un segno
 * all'inizio vale per tutto: "-1g 3h" = indietro di 27 ore). `null` se il
 * testo non è valido (anche solo in parte) o lo spostamento è nullo.
 */
export function parseShift(v: string): number | null {
  const units = { ...UNITS, ...(lang === "uk" ? UNITS_UK : lang === "ru" ? UNITS_RU : {}) };
  let s = v.replace(/[−–]/g, "-").trim().toLowerCase();
  let sign = 1;
  if (s.startsWith("+") || s.startsWith("-")) { sign = s[0] === "-" ? -1 : 1; s = s.slice(1).trim(); }
  if (!s) return null;
  // Ogni pezzo è numero + unità; tra un pezzo e l'altro spazi o virgole.
  const re = /(\d+)\s*([\p{L}]+)[\s,]*/uy;
  let total = 0;
  while (re.lastIndex < s.length) {
    const m = re.exec(s);
    const k = m ? units[m[2]] : undefined;
    if (!m || k === undefined) return null;
    total += +m[1] * k;
  }
  return total ? sign * total : null;
}

/** Nuova data per un elemento; `null` se annullato o non valida (con avviso). */
export async function askDate(current: number): Promise<number | null> {
  const v = await dialog.prompt(t("date.title"), fmtInputDate(current), { message: t("date.formatMsg"), ok: t("common.save") });
  if (v === null) return null;
  const ts = parseInputDate(v);
  if (ts === null) await dialog.alert(t("date.invalid"), t("date.invalidMsg"));
  return ts;
}

/** Spostamento in secondi per `count` elementi; `null` se annullato o non valido (con avviso). */
export async function askShift(count: number): Promise<number | null> {
  const v = await dialog.prompt(t("date.shiftTitle", { count }), "+1h", { message: t("date.shiftMsg"), ok: t("date.shiftOk") });
  if (v === null) return null;
  const shift = parseShift(v);
  if (shift === null) await dialog.alert(t("date.shiftInvalid"), t("date.shiftInvalidMsg"));
  return shift;
}
