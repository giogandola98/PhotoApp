// Asks for a date, or a date shift, with input validation.
import { fmtInputDate, parseInputDate } from "./api";
import { dialog } from "./dialog";
import { t, lang } from "./i18n";

/** Units valid in every language (days: g it, d en/es/pt, j fr, t de). */
const UNITS: Record<string, number> = {
  d: 86400, g: 86400, j: 86400, t: 86400,
  h: 3600,
  m: 60, min: 60,
  s: 1, sec: 1,
};
/** Cyrillic units: "г" and "год" are hours in Ukrainian but years in Russian. */
const UNITS_UK: Record<string, number> = { "д": 86400, "дн": 86400, "г": 3600, "год": 3600, "хв": 60, "с": 1, "сек": 1 };
const UNITS_RU: Record<string, number> = { "д": 86400, "дн": 86400, "ч": 3600, "м": 60, "мин": 60, "с": 1, "сек": 1 };

/**
 * Shift in seconds from a text like "+1h", "-30m", "-1d 3h" (a sign at the
 * start applies to everything: "-1d 3h" = back by 27 hours). `null` if the
 * text is not valid (even only in part) or the shift is zero.
 */
export function parseShift(v: string): number | null {
  const units = { ...UNITS, ...(lang === "uk" ? UNITS_UK : lang === "ru" ? UNITS_RU : {}) };
  let s = v.replace(/[−–]/g, "-").trim().toLowerCase();
  let sign = 1;
  if (s.startsWith("+") || s.startsWith("-")) { sign = s[0] === "-" ? -1 : 1; s = s.slice(1).trim(); }
  if (!s) return null;
  // Each piece is number + unit; spaces or commas between pieces.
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

/** New date for an item; `null` if cancelled or invalid (with a warning). */
export async function askDate(current: number): Promise<number | null> {
  const v = await dialog.prompt(t("date.title"), fmtInputDate(current), { message: t("date.formatMsg"), ok: t("common.save") });
  if (v === null) return null;
  const ts = parseInputDate(v);
  if (ts === null) await dialog.alert(t("date.invalid"), t("date.invalidMsg"));
  return ts;
}

/** Shift in seconds for `count` items; `null` if cancelled or invalid (with a warning). */
export async function askShift(count: number): Promise<number | null> {
  const v = await dialog.prompt(t("date.shiftTitle", { count }), "+1h", { message: t("date.shiftMsg"), ok: t("date.shiftOk") });
  if (v === null) return null;
  const shift = parseShift(v);
  if (shift === null) await dialog.alert(t("date.shiftInvalid"), t("date.shiftInvalidMsg"));
  return shift;
}
