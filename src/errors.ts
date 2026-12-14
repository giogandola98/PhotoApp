/**
 * Typed backend errors: the message arrives as "[code] text" (see
 * `photocore::error::with_code`), with a code of only lowercase letters and
 * underscores. The only place that knows this format.
 */
const CODE_RE = /^\[([a-z_]+)\] /;

/** Error type ("no_space", "locked", "too_new"), if the message has one. */
export function errorCode(msg: string): string | null {
  return CODE_RE.exec(msg)?.[1] ?? null;
}

/** The message without the leading code, to show to the user. */
export function stripCode(msg: string): string {
  return msg.replace(CODE_RE, "");
}

/** Text of any error to show to the user, without the code. */
export function errorText(e: unknown): string {
  return stripCode(String(e));
}
