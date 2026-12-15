// Small helpers without DOM or backend dependencies.

/** Does nothing: for `.catch(noop)` where a failure needs no reaction. */
export const noop = (): void => {};

/** A delayed call that restarts on every `call()`. */
export interface Debounced {
  /** (Re)starts the wait: `fn` runs `ms` after the last call. */
  call(): void;
  /** Drops a pending run, if any. */
  cancel(): void;
}

/** Runs `fn` once, `ms` after the last of a burst of calls. */
export function debounce(fn: () => void, ms: number): Debounced {
  let timer = 0;
  return {
    call() { clearTimeout(timer); timer = window.setTimeout(fn, ms); },
    cancel() { clearTimeout(timer); timer = 0; },
  };
}
