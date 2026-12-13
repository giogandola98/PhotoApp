// Copia di sicurezza: elenco delle destinazioni con il loro stato, aggiunta
// di una cartella o di un disco, azioni (copia ora, sospendi, rimuovi) e
// conferme richieste dal motore (subentro, eliminazioni sospese).
import { open } from "@tauri-apps/plugin-dialog";
import { api, h, fmtInt, type BackupDest, type BackupProgress } from "./api";
import { dialog } from "./dialog";
import { errorText } from "./errors";
import { locale, t } from "./i18n";

let whenFmt: Intl.DateTimeFormat | undefined;
/** Data e ora locali di un istante UTC (secondi). */
const fmtWhen = (ts: number) =>
  (whenFmt ??= new Intl.DateTimeFormat(locale, { dateStyle: "medium", timeStyle: "short" })).format(new Date(ts * 1000));

/** Errori del motore con un codice proprio (vedi photobackup::BackupError
 * e RunEnd): testo tradotto. Gli altri sono messaggi di sistema. */
const ERROR_KEYS = {
  not_empty: "bk.errNotEmpty",
  other_library: "bk.errOtherLibrary",
  too_new: "bk.errTooNew",
  bad_marker: "bk.errBadMarker",
  missing: "bk.errMissing",
  detached: "bk.errDetached",
  unreachable: "bk.unreachable",
  library_changed: "bk.errLibraryChanged",
  damaged: "bk.errDamaged",
  incomplete: "bk.errIncomplete",
} as const;

function errorLine(e: string): string {
  // hasOwnProperty e non Object.hasOwn: WebKit di macOS 11-12 non aggiornati.
  return Object.prototype.hasOwnProperty.call(ERROR_KEYS, e) ? t(ERROR_KEYS[e as keyof typeof ERROR_KEYS]) : t("bk.lastError", { error: e });
}

/** Testo dell'avanzamento di un giro (barra laterale). */
export function progressLine(p: BackupProgress): string {
  switch (p.phase) {
    case "snapshot": return t("bk.phaseSnapshot");
    case "originals": return t("bk.phaseOriginals", { done: fmtInt(p.done), total: fmtInt(p.total) });
    case "edits": return t("bk.phaseEdits");
    case "finish": return t("bk.phaseFinish");
    case "cleanup": return t("bk.phaseCleanup");
  }
}

/** Avviso per le destinazioni copiate da troppo tempo (barra laterale), o "". */
export function staleLine(list: readonly BackupDest[]): string {
  const on = list.filter((d) => d.enabled);
  if (on.some((d) => d.age === "alarm")) return t("bk.alarm");
  if (on.some((d) => d.age === "warn")) return t("bk.warn");
  return "";
}

function destRow(d: BackupDest, refresh: (p: Promise<BackupDest[]>, reload?: boolean) => void): HTMLElement {
  const lines: (string | HTMLElement)[] = [];
  if (!d.enabled) lines.push(t("bk.paused"));
  else if (d.reachable === false && d.last_error !== "unreachable") lines.push(t("bk.unreachable"));
  lines.push(d.last_ok ? t("bk.lastOk", { when: fmtWhen(d.last_ok) }) : t("bk.never"));
  if (d.remaining) lines.push(t("bk.remaining", { count: d.remaining }));
  if (d.last_error && d.last_error !== "take_over") lines.push(h("span", { class: "danger-text" }, errorLine(d.last_error)));
  if (d.age !== "ok" && d.enabled) lines.push(h("span", { class: "danger-text" }, t(d.age === "alarm" ? "bk.alarm" : "bk.warn")));

  const cloud = h("input", { type: "checkbox", checked: d.cloud, "data-action": "cloud" });
  // Se il cambio non riesce, l'elenco riletto rimette la casella com'era.
  cloud.addEventListener("change", () => refresh(api.backupSetCloud(d.id, cloud.checked), true));
  /** Pulsante con il nome della destinazione per i lettori di schermo (le righe si ripetono). */
  const btn = (key: string, label: string, onclick: () => unknown, extra: Record<string, unknown> = {}) =>
    h("button", { class: "btn", "data-action": key, "aria-label": `${label} – ${d.name}`, onclick, ...extra }, label);

  const actions: HTMLElement[] = [];
  if (d.take_over !== null) {
    actions.push(h("button", { class: "btn primary", "data-action": "takeover", onclick: async () => {
      if (await dialog.confirm(t("bk.takeOverQ"), t("bk.takeOverMsg", { name: d.name }), t("bk.takeOver"))) {
        refresh(api.backupRunNow(d.id, { takeOver: true }).then(() => api.backupDestinations()));
      }
    } }, t("bk.takeOver")));
  }
  if (d.last_error === "missing") {
    actions.push(h("button", { class: "btn", "data-action": "startover", onclick: async () => {
      if (await dialog.confirm(t("bk.startOverQ"), t("bk.startOverMsg", { name: d.name }), t("bk.startOver"), true)) {
        // Solo "rifai da capo": non vale come subentro a un'altra installazione.
        refresh(api.backupRunNow(d.id, { restart: true }).then(() => api.backupDestinations()));
      }
    } }, t("bk.startOver")));
  }
  if (d.pending_deletes > 0) {
    actions.push(h("button", { class: "btn", "data-action": "deletes", onclick: async () => {
      if (await dialog.confirm(t("bk.deletesQ", { count: d.pending_deletes }), t("bk.deletesMsg"), t("bk.deletesOk"), true)) {
        refresh(api.backupRunNow(d.id, { confirmDeletes: true }).then(() => api.backupDestinations()));
      }
    } }, t("bk.deletesOk")));
  }
  actions.push(
    d.running
      // Stesso `data-action` per "Copia ora" e "Ferma": il fuoco resta sul
      // pulsante quando l'uno diventa l'altro.
      ? btn("run", t("common.stop"), () => refresh(api.backupCancel().then(() => api.backupDestinations())))
      : btn("run", t("bk.now"), () => refresh(api.backupRunNow(d.id).then(() => api.backupDestinations())), { disabled: !d.enabled }),
    btn("pause", d.enabled ? t("bk.pause") : t("bk.resume"), () => refresh(api.backupSetEnabled(d.id, !d.enabled))),
    btn("remove", t("common.remove"), async () => {
      if (await dialog.confirm(t("bk.removeQ"), t("bk.removeMsg", { name: d.name }), t("common.remove"), true)) refresh(api.backupRemove(d.id));
    }),
  );
  return h("li", { class: "bk-dest", "data-dest": d.id },
    h("div", { class: "bk-name" }, d.name),
    d.config.path ? h("div", { class: "muted bk-path" }, d.config.path) : "",
    ...lines.map((l) => h("div", { class: "muted" }, l)),
    h("label", { class: "check" }, cloud, t("bk.cloud")),
    h("div", { class: "row bk-actions" }, ...actions),
  );
}

/** Opzioni → Copia di sicurezza… */
export async function backupDialog(): Promise<void> {
  const list = h("ul", { class: "backup-list bk-list", "aria-label": t("bk.title") });
  const render = (dests: BackupDest[]) => {
    // Il fuoco resta sullo stesso pulsante della stessa destinazione anche
    // quando l'elenco si ridisegna (lo stato cambia spesso durante un giro).
    const active = document.activeElement as HTMLElement | null;
    const dest = active?.closest<HTMLElement>("[data-dest]")?.dataset.dest;
    const action = active?.dataset.action;
    list.replaceChildren(...(dests.length
      ? dests.map((d) => destRow(d, refresh))
      : [h("li", { class: "muted" }, t("bk.none"))]));
    if (dest && action && !list.contains(document.activeElement)) {
      // Lo stesso controllo; se non c'è più, il primo della stessa riga o
      // dell'elenco (destinazione rimossa): il fuoco non torna all'inizio.
      const row = list.querySelector<HTMLElement>(`[data-dest="${CSS.escape(dest)}"]`);
      (row?.querySelector<HTMLElement>(`[data-action="${CSS.escape(action)}"]`)
        ?? row?.querySelector<HTMLElement>("[data-action]")
        ?? list.querySelector<HTMLElement>("[data-action]")
        ?? addBtn).focus();
    }
  };
  // Solo la risposta più recente conta: richieste concluse fuori ordine non
  // rimettono un elenco vecchio. `reload`: dopo un errore si rilegge lo stato.
  let seq = 0;
  const refresh = (p: Promise<BackupDest[]>, reload = false) => {
    const n = ++seq;
    p.then((d) => { if (n === seq) render(d); }).catch((e) => {
      void dialog.alert(t("common.opFailed"), errorText(e));
      if (reload) refresh(api.backupDestinations());
    });
  };
  refresh(api.backupDestinations());
  // Lo stato cambia da solo (giro iniziato o finito, disco collegato).
  const un = api.onBackupStatus(() => refresh(api.backupDestinations()));
  const add = async () => {
    let sel: string | string[] | null;
    try { sel = await open({ directory: true, title: t("bk.pickFolder") }); } catch (e) { return dialog.alert(t("bk.addFailed"), errorText(e)); }
    if (typeof sel !== "string") return;
    // Il risultato si mostra sempre: un aggiornamento partito nel frattempo
    // può aver letto l'elenco prima dell'aggiunta.
    ++seq;
    try { render(await api.backupAddFolder(sel)); } catch (e) { void dialog.alert(t("bk.addFailed"), errorText(e)); }
  };
  const addBtn = h("button", { class: "btn", onclick: () => void add() }, t("bk.addFolder"));
  await dialog.custom<null>({
    title: t("bk.title"),
    message: t("bk.intro"),
    cls: "wide",
    body: [list, addBtn],
    buttons: [{ label: t("common.close"), value: null, primary: true }],
    cancel: null,
    onClose: () => { un.then((f) => f()).catch(() => {}); },
  });
}
