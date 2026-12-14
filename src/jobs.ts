// Operazioni lunghe in sottofondo (import, export, verifica della libreria):
// pannello di avanzamento con Stop, esclusione reciproca, errori.
import type { UnlistenFn } from "@tauri-apps/api/event";
import { h } from "./api";
import { dialog } from "./dialog";
import { errorText } from "./errors";
import { t, type Key } from "./i18n";

type JobKind = "import" | "export" | "rebuild" | "enhance";
/** Cosa non può girare insieme: import e verifica toccano gli stessi file. */
const CONFLICTS: Record<JobKind, JobKind[]> = {
  import: ["import", "rebuild"],
  rebuild: ["import", "rebuild"],
  export: ["export"],
  enhance: ["enhance"],
};

interface Panel {
  el: HTMLElement;
  detail: HTMLElement;
  /** Vero dopo Stop: il comando sta terminando. */
  stopping: boolean;
  set(done: number, total: number, text: string): void;
}

/** Messaggio breve in basso, che sparisce da solo. */
export function notice(text: string) {
  const n = h("div", { class: "notice", role: "status" }, text);
  document.body.append(n);
  setTimeout(() => n.remove(), 7000);
}

/** Per gli id delle etichette dei pannelli. */
let panelSeq = 0;

export class Jobs {
  /** Pannelli di avanzamento, impilati in basso a destra. */
  readonly panels = h("div", { class: "panels" });
  private running = new Set<JobKind>();
  /** Chiamata quando un'operazione inizia o finisce. */
  onChange: () => void = () => {};

  has(k: JobKind) { return this.running.has(k); }
  get any() { return this.running.size > 0; }

  /** Avvisa se c'è già un'operazione in corso; vero se si può procedere. */
  canStart(kind: JobKind | "any"): boolean {
    const busy = kind === "any" ? this.any : CONFLICTS[kind].some((k) => this.running.has(k));
    if (busy) void dialog.alert(t("job.busy"), t("job.busyMsg"));
    return !busy;
  }

  /** Barra di avanzamento con pulsante Stop (se `onStop`), nella pila in basso a destra. */
  panel(startLabel: string, onStop?: () => void): Panel {
    const fill = h("div", { class: "bar-fill" });
    const label = h("div", { class: "imp-label", id: `job-label-${++panelSeq}` }, startLabel);
    // Barra di avanzamento per i lettori di schermo, con il nome dell'etichetta sopra.
    const bar = h("div", { class: "bar", role: "progressbar", "aria-valuemin": "0", "aria-valuemax": "100", "aria-valuenow": "0", "aria-labelledby": label.id }, fill);
    const detail = h("div", { class: "muted imp-detail" });
    const stop = onStop ? h("button", { class: "btn" }, t("common.stop")) : null;
    const p: Panel = {
      el: h("div", { class: "import-panel" }, label, bar, detail, stop),
      detail, stopping: false,
      set(done, total, text) {
        const pct = total ? Math.min(100, (100 * done) / total) : 0;
        fill.style.width = `${pct}%`;
        bar.setAttribute("aria-valuenow", String(Math.round(pct)));
        if (!p.stopping) label.textContent = text;
      },
    };
    // Stop: risposta immediata, il pannello si chiude quando il comando termina.
    stop?.addEventListener("click", () => {
      if (p.stopping) return;
      p.stopping = true;
      stop.disabled = true;
      label.textContent = t("common.stopping");
      onStop!();
    });
    this.panels.append(p.el);
    return p;
  }

  /**
   * Esegue un'operazione lunga: pannello, ascolto dell'avanzamento, Stop,
   * errore in una finestra. `null` se non è partita o è fallita.
   */
  async run<T>(kind: JobKind, o: {
    label: string;
    cancel: () => Promise<unknown>;
    listen: (p: Panel) => Promise<UnlistenFn>;
    run: () => Promise<T>;
    failed: Key;
    /** Testo dell'errore da mostrare; `null`: lo gestisce il chiamante (niente finestra). */
    errorText?: (e: unknown) => string | null;
  }): Promise<{ value: T; stopped: boolean } | null> {
    if (!this.canStart(kind)) return null;
    this.running.add(kind);
    this.onChange();
    const p = this.panel(o.label, () => { o.cancel().catch(() => {}); });
    let un: UnlistenFn | undefined;
    try {
      un = await o.listen(p);
      const value = await o.run();
      return { value, stopped: p.stopping };
    } catch (e) {
      const msg = o.errorText ? o.errorText(e) : errorText(e);
      if (msg !== null) void dialog.alert(t(o.failed), msg);
      return null;
    } finally {
      un?.();
      p.el.remove();
      this.running.delete(kind);
      this.onChange();
    }
  }
}
