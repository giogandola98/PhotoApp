/**
 * Errori del backend con un tipo: il messaggio arriva come
 * "[codice] testo" (vedi `photocore::error::with_code`), con un codice di sole
 * lettere minuscole e trattini bassi. Unico punto che conosce questo formato.
 */
const CODE_RE = /^\[([a-z_]+)\] /;

/** Tipo dell'errore ("no_space", "locked", "too_new"), se il messaggio ne ha uno. */
export function errorCode(msg: string): string | null {
  return CODE_RE.exec(msg)?.[1] ?? null;
}

/** Il messaggio senza il codice iniziale, da mostrare all'utente. */
export function stripCode(msg: string): string {
  return msg.replace(CODE_RE, "");
}

/** Testo di un errore qualunque da mostrare all'utente, senza il codice. */
export function errorText(e: unknown): string {
  return stripCode(String(e));
}
