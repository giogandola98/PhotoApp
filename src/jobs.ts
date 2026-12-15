// Long background operations (import, export, library verification):
// progress panel with Stop, mutual exclusion, errors.
import type { UnlistenFn } from "@tauri-apps/api/event";
import { h } from "./api";
import { dialog } from "./dialog";
import { errorText } from "./errors";
import { t, type Key } from "./i18n";

type JobKind = "import" | "export" | "rebuild" | "enhance";
/** What cannot run together: import and verification touch the same files. */
const CONFLICTS: Record<JobKind, JobKind[]> = {
  import: ["import", "rebuild"],
  rebuild: ["import", "rebuild"],
  export: ["export"],
  enhance: ["enhance"],
};

interface Panel {
  el: HTMLElement;
  detail: HTMLElement;
  /** True after Stop: the command is finishing. */
  stopping: boolean;
  set(done: number, total: number, text: string): void;
}

/** Short message at the bottom that disappears by itself. */
export function notice(text: string) {
  const n = h("div", { class: "notice", role: "status" }, text);
  document.body.append(n);
  setTimeout(() => n.remove(), 7000);
}

/** For the ids of the panel labels. */
let panelSeq = 0;

export class Jobs {
  /** Progress panels, stacked at the bottom right. */
  readonly panels = h("div", { class: "panels" });
  private running = new Set<JobKind>();
  /** Called when an operation starts or ends. */
  onChange: () => void = () => {};

  has(k: JobKind) { return this.running.has(k); }
  get any() { return this.running.size > 0; }

  /** Warns if an operation is already running; true if it can proceed. */
  canStart(kind: JobKind | "any"): boolean {
    const busy = kind === "any" ? this.any : CONFLICTS[kind].some((k) => this.running.has(k));
    if (busy) void dialog.alert(t("job.busy"), t("job.busyMsg"));
    return !busy;
  }

  /** Progress bar with Stop button (if `onStop`), in the stack at the bottom right. */
  panel(startLabel: string, onStop?: () => void): Panel {
    const fill = h("div", { class: "bar-fill" });
    const label = h("div", { class: "imp-label", id: `job-label-${++panelSeq}` }, startLabel);
    // Progress bar for screen readers, named by the label above it.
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
    // Stop: immediate response, the panel closes when the command ends.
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
   * Runs a long operation: panel, progress listening, Stop, error in a
   * dialog. `null` if it did not start or it failed.
   */
  async run<T>(kind: JobKind, o: {
    label: string;
    cancel: () => Promise<unknown>;
    listen: (p: Panel) => Promise<UnlistenFn>;
    run: () => Promise<T>;
    failed: Key;
    /** Error text to show; `null`: the caller handles it (no dialog). */
    errorText?: (e: unknown) => string | null;
  }): Promise<{ value: T; stopped: boolean } | null> {
    if (!this.canStart(kind)) return null;
    this.running.add(kind);
    this.onChange();
    const p = this.panel(o.label, () => { o.cancel().catch((e) => console.warn("job cancel", e)); });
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
