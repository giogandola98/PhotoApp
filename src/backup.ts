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

/** Errori del motore con un codice proprio (vedi photobackup::BackupError). */
function errorLine(e: string): string {
  if (e === "not_empty") return t("bk.errNotEmpty");
  if (e === "other_library") return t("bk.errOtherLibrary");
  if (e === "too_new") return t("bk.errTooNew");
  return t("bk.lastError", { error: e });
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

function destRow(d: BackupDest, refresh: (p: Promise<BackupDest[]>) => void): HTMLElement {
  const lines: (string | HTMLElement)[] = [];
  if (!d.enabled) lines.push(t("bk.paused"));
  else if (d.reachable === false) lines.push(t("bk.unreachable"));
  lines.push(d.last_ok ? t("bk.lastOk", { when: fmtWhen(d.last_ok) }) : t("bk.never"));
  if (d.remaining) lines.push(t("bk.remaining", { count: d.remaining }));
  if (d.last_error && d.last_error !== "take_over") lines.push(h("span", { class: "danger-text" }, errorLine(d.last_error)));
  if (d.age !== "ok" && d.enabled) lines.push(h("span", { class: "danger-text" }, t(d.age === "alarm" ? "bk.alarm" : "bk.warn")));

  const cloud = h("input", { type: "checkbox", checked: d.cloud });
  cloud.addEventListener("change", () => refresh(api.backupSetCloud(d.id, cloud.checked)));

  const actions: HTMLElement[] = [];
  if (d.take_over !== null) {
    actions.push(h("button", { class: "btn primary", onclick: async () => {
      if (await dialog.confirm(t("bk.takeOverQ"), t("bk.takeOverMsg", { name: d.name }), t("bk.takeOver"))) {
        refresh(api.backupRunNow(d.id, true, false).then(() => api.backupDestinations()));
      }
    } }, t("bk.takeOver")));
  }
  if (d.pending_deletes > 0) {
    actions.push(h("button", { class: "btn", onclick: async () => {
      if (await dialog.confirm(t("bk.deletesQ", { count: d.pending_deletes }), t("bk.deletesMsg"), t("bk.deletesOk"), true)) {
        refresh(api.backupRunNow(d.id, false, true).then(() => api.backupDestinations()));
      }
    } }, t("bk.deletesOk")));
  }
  actions.push(
    h("button", { class: "btn", disabled: d.running || !d.enabled, onclick: () => refresh(api.backupRunNow(d.id).then(() => api.backupDestinations())) }, t("bk.now")),
    h("button", { class: "btn", onclick: () => refresh(api.backupSetEnabled(d.id, !d.enabled)) }, d.enabled ? t("bk.pause") : t("bk.resume")),
    h("button", { class: "btn", onclick: async () => {
      if (await dialog.confirm(t("bk.removeQ"), t("bk.removeMsg", { name: d.name }), t("common.remove"), true)) refresh(api.backupRemove(d.id));
    } }, t("common.remove")),
  );
  return h("li", { class: "bk-dest" },
    h("div", { class: "bk-name", title: d.config.path ?? "" }, d.name),
    ...lines.map((l) => h("div", { class: "muted" }, l)),
    h("label", { class: "check" }, cloud, t("bk.cloud")),
    h("div", { class: "row bk-actions" }, ...actions),
  );
}

/** Opzioni → Copia di sicurezza… */
export async function backupDialog(): Promise<void> {
  const list = h("ul", { class: "backup-list bk-list" });
  const render = (dests: BackupDest[]) => {
    list.replaceChildren(...(dests.length
      ? dests.map((d) => destRow(d, refresh))
      : [h("li", { class: "muted" }, t("bk.none"))]));
  };
  const refresh = (p: Promise<BackupDest[]>) => {
    p.then(render).catch((e) => dialog.alert(t("common.opFailed"), errorText(e)));
  };
  refresh(api.backupDestinations());
  // Lo stato cambia da solo (giro iniziato o finito, disco collegato).
  const un = api.onBackupStatus(() => refresh(api.backupDestinations()));
  const add = async () => {
    const sel = await open({ directory: true, title: t("bk.pickFolder") });
    if (typeof sel !== "string") return;
    try { render(await api.backupAddFolder(sel)); } catch (e) { void dialog.alert(t("bk.addFailed"), errorText(e)); }
  };
  await dialog.custom<null>({
    title: t("bk.title"),
    message: t("bk.intro"),
    cls: "wide",
    body: [list, h("button", { class: "btn", onclick: () => void add() }, t("bk.addFolder"))],
    buttons: [{ label: t("common.close"), value: null, primary: true }],
    cancel: null,
    onClose: () => { void un.then((f) => f()); },
  });
}
