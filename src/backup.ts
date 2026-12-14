// Copia di sicurezza: elenco delle destinazioni con il loro stato, aggiunta
// di una cartella o di un disco, di una cartella cifrata o di un bucket S3,
// azioni (copia ora, sospendi, rimuovi) e conferme richieste dal motore
// (subentro, eliminazioni sospese). Password e chiavi vanno solo verso Rust,
// che le tiene nel portachiavi del sistema: nessun comando le restituisce.
import { open } from "@tauri-apps/plugin-dialog";
import { api, h, fmtInt, fmtFull, formatBytes, type BackupDest, type BackupProgress, type NewRemote, type RestoreDone, type RestoreFrom, type RestoreProgress, type RestoreSummary, type S3Config } from "./api";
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
  key_changed: "bk.errKeyChanged",
  needs_setup: "bk.errNeedsSetup",
  secret_missing: "bk.errSecretMissing",
  wrong_password: "bk.errWrongPassword",
  no_space: "bk.errNoSpace",
  not_encrypted: "bk.errNotEncrypted",
} as const;

/** Lunghezza minima della password della copia (come photobackup::crypto). */
const MIN_PASSWORD = 10;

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
  const s3 = d.config.s3;
  const where = d.config.path ?? (s3 ? `${s3.bucket}${s3.prefix ? `/${s3.prefix}` : ""} – ${s3.endpoint}` : "");
  return h("li", { class: "bk-dest", "data-dest": d.id },
    h("div", { class: "bk-name" }, d.name, d.config.recipient ? h("span", { class: "muted" }, ` · ${t("bk.encrypted")}`) : ""),
    where ? h("div", { class: "muted bk-path" }, where) : "",
    ...lines.map((l) => h("div", { class: "muted" }, l)),
    // Solo le cartelle possono stare in una cartella sincronizzata dal cloud.
    d.kind === "s3" ? "" : h("label", { class: "check" }, cloud, t("bk.cloud")),
    h("div", { class: "row bk-actions" }, ...actions),
  );
}

/** Campo con etichetta per le finestre. */
function field(label: string, input: HTMLElement): HTMLElement {
  return h("label", { class: "field" }, label, input);
}

/** Campi della password di una copia cifrata (due volte e la conferma di
 * aver capito); `read` restituisce la password o un messaggio d'errore. */
function passwordFields(): { nodes: HTMLElement[]; read: () => { password: string } | { error: string } } {
  const pw = h("input", { class: "dlg-input", type: "password", autocomplete: "new-password", spellcheck: false });
  const pw2 = h("input", { class: "dlg-input", type: "password", autocomplete: "new-password", spellcheck: false });
  const ack = h("input", { type: "checkbox" });
  return {
    nodes: [
      field(t("bk.password", { count: MIN_PASSWORD }), pw),
      field(t("bk.password2"), pw2),
      h("label", { class: "check" }, ack, t("bk.passwordAck")),
    ],
    read: () => {
      // Lunghezza in caratteri come in Rust (non in unità UTF-16).
      if ([...pw.value].length < MIN_PASSWORD) return { error: t("bk.passwordShort", { count: MIN_PASSWORD }) };
      if (pw.value !== pw2.value) return { error: t("bk.passwordMismatch") };
      if (!ack.checked) return { error: t("bk.passwordAckNeeded") };
      return { password: pw.value };
    },
  };
}

/** Finestra con un modulo: `submit` restituisce un messaggio d'errore da
 * mostrare (la finestra resta aperta) o `null` se è andata. Invio conferma;
 * Esc e il clic fuori non chiudono durante l'operazione. Alla chiusura i
 * campi password si svuotano. */
function formDialog(title: string, message: string, body: HTMLElement[], submit: () => Promise<string | null>, ok = t("bk.add")): Promise<boolean> {
  const err = h("p", { class: "danger-text", role: "alert" });
  const okBtn = h("button", { class: "btn primary" }, ok);
  const cancelBtn = h("button", { class: "btn" }, t("common.cancel"));
  return dialog.custom<boolean>((close) => {
    let busy = false;
    const go = async () => {
      if (busy) return;
      busy = true;
      okBtn.disabled = cancelBtn.disabled = true;
      err.textContent = t("bk.adding");
      try {
        const e = await submit();
        if (e === null) return close(true);
        err.textContent = e;
      } finally {
        busy = false;
        okBtn.disabled = cancelBtn.disabled = false;
      }
    };
    okBtn.addEventListener("click", () => void go());
    cancelBtn.addEventListener("click", () => { if (!busy) close(false); });
    const first = body.map((b) => b.querySelector<HTMLElement>("input, select") ?? (b.matches("input, select") ? b : null)).find((x) => x) ?? undefined;
    return {
      title, message, cls: "wide", body: [...body, err], buttons: [cancelBtn, okBtn], cancel: false,
      enter: () => { void go(); return undefined; },
      focus: first,
      escape: () => !busy,
      onClose: () => { for (const b of body) for (const i of b.querySelectorAll<HTMLInputElement>("input[type=password]")) i.value = ""; },
    };
  });
}

/** Errore di un comando come testo per la finestra. */
function failText(e: unknown): string {
  const s = errorText(e);
  return Object.prototype.hasOwnProperty.call(ERROR_KEYS, s) ? errorLine(s) : s;
}

/** Opzioni → Copia di sicurezza → cartella cifrata. */
async function addEncryptedFolder(render: (d: BackupDest[]) => void): Promise<void> {
  let sel: string | string[] | null;
  try { sel = await open({ directory: true, title: t("bk.pickFolder") }); } catch (e) { return dialog.alert(t("bk.addFailed"), errorText(e)); }
  if (typeof sel !== "string") return;
  const path = sel;
  const pw = passwordFields();
  await formDialog(t("bk.encTitle"), t("bk.encMsg"), pw.nodes, async () => {
    const r = pw.read();
    if ("error" in r) return r.error;
    try {
      render(await api.backupAddRemote({ kind: "folder-encrypted", path, encrypt: true, password: r.password }));
      return null;
    } catch (e) { return failText(e); }
  });
}

/** Servizi S3 noti: indirizzo (con `{region}`), regione predefinita, stile degli indirizzi. */
const S3_PRESETS: Record<string, { endpoint: string; region: string; path: boolean }> = {
  aws: { endpoint: "https://s3.{region}.amazonaws.com", region: "eu-central-1", path: false },
  b2: { endpoint: "https://s3.{region}.backblazeb2.com", region: "eu-central-003", path: false },
  r2: { endpoint: "", region: "auto", path: true },
  wasabi: { endpoint: "https://s3.{region}.wasabisys.com", region: "eu-central-1", path: false },
  other: { endpoint: "", region: "us-east-1", path: true },
};

/** Campi di una destinazione S3 (con i preset dei servizi noti). */
function s3Fields(): { nodes: HTMLElement[]; read: () => { cfg: S3Config; secret: string } | { error: string } } {
  const inp = (attrs: Record<string, unknown> = {}) => h("input", { class: "dlg-input", spellcheck: false, autocomplete: "off", ...attrs });
  const service = h("select", { class: "dlg-input" },
    h("option", { value: "aws" }, "Amazon S3"),
    h("option", { value: "b2" }, "Backblaze B2"),
    h("option", { value: "r2" }, "Cloudflare R2"),
    h("option", { value: "wasabi" }, "Wasabi"),
    h("option", { value: "other" }, t("bk.s3Other")));
  const endpoint = inp();
  const region = inp();
  const bucket = inp();
  const prefix = inp({ value: "PhotoApp" });
  const key = inp();
  const secret = inp({ type: "password" });
  const pathStyle = h("input", { type: "checkbox" });
  const http = h("input", { type: "checkbox" });
  // L'indirizzo segue la regione finché l'utente non lo cambia a mano.
  let endpointTouched = false;
  const fill = () => {
    const p = S3_PRESETS[service.value];
    if (!endpointTouched) endpoint.value = p.endpoint.replace("{region}", region.value.trim() || p.region);
    // R2: l'indirizzo contiene l'identificativo dell'account, solo come esempio.
    endpoint.placeholder = service.value === "r2" ? "https://<account-id>.r2.cloudflarestorage.com" : "";
  };
  service.addEventListener("change", () => {
    const p = S3_PRESETS[service.value];
    region.value = p.region;
    pathStyle.checked = p.path;
    endpointTouched = false;
    fill();
  });
  region.addEventListener("input", fill);
  endpoint.addEventListener("input", () => { endpointTouched = true; });
  region.value = S3_PRESETS.aws.region;
  fill();
  return {
    nodes: [
      field(t("bk.s3Service"), service),
      field(t("bk.s3Endpoint"), endpoint),
      field(t("bk.s3Region"), region),
      field(t("bk.s3Bucket"), bucket),
      field(t("bk.s3Prefix"), prefix),
      field(t("bk.s3Key"), key),
      field(t("bk.s3Secret"), secret),
      h("label", { class: "check" }, pathStyle, t("bk.s3PathStyle")),
      h("label", { class: "check" }, http, t("bk.s3Http")),
    ],
    read: () => {
      const cfg: S3Config = {
        endpoint: endpoint.value.trim(),
        region: region.value.trim(),
        bucket: bucket.value.trim(),
        prefix: prefix.value.trim(),
        path_style: pathStyle.checked,
        access_key: key.value.trim(),
        allow_http: http.checked,
      };
      if (!cfg.endpoint || !cfg.region || !cfg.bucket || !cfg.access_key || !secret.value) return { error: t("bk.s3Missing") };
      return { cfg, secret: secret.value };
    },
  };
}

/** Opzioni → Copia di sicurezza → S3. */
async function addS3(render: (d: BackupDest[]) => void): Promise<void> {
  const s3 = s3Fields();
  const encrypt = h("input", { type: "checkbox", checked: true });
  const pw = passwordFields();
  const pwBox = h("div", { class: "field-group" }, ...pw.nodes);
  encrypt.addEventListener("change", () => { pwBox.hidden = !encrypt.checked; });
  await formDialog(t("bk.s3Title"), t("bk.s3Msg"), [
    ...s3.nodes,
    h("label", { class: "check" }, encrypt, t("bk.encrypt")),
    pwBox,
  ], async () => {
    const c = s3.read();
    if ("error" in c) return c.error;
    const req: NewRemote = { kind: "s3", s3: c.cfg, s3Secret: c.secret, encrypt: encrypt.checked };
    if (encrypt.checked) {
      const r = pw.read();
      if ("error" in r) return r.error;
      req.password = r.password;
    } else if (!(await dialog.confirm(t("bk.noEncryptQ"), t("bk.noEncryptMsg"), t("bk.noEncryptOk"), true))) {
      return "";
    }
    let added: BackupDest[];
    // Elenco di prima, per riconoscere la nuova; se non si legge, niente avviso.
    const before = await api.backupDestinations().then((l) => new Set(l.map((x) => x.id)), () => null);
    try {
      added = await api.backupAddRemote(req);
      render(added);
    } catch (e) { return failText(e); }
    // Bucket senza protezione dalle eliminazioni: si avvisa (non blocca).
    const d = before ? added.find((x) => x.kind === "s3" && !before.has(x.id)) : undefined;
    if (d && (await api.backupS3Protection(d.id).catch(() => null)) === false) {
      void dialog.alert(t("bk.s3UnprotectedQ"), t("bk.s3UnprotectedMsg"));
    }
    return null;
  });
}

// ---------- Ripristino ----------

/** Testo di una fase del ripristino. */
function restoreLine(p: RestoreProgress): string {
  switch (p.phase) {
    case "catalog": return t("rs.phaseCatalog");
    case "originals": return t("rs.phaseOriginals", { done: fmtInt(p.done), total: fmtInt(p.total), size: formatBytes(p.bytes) });
    case "edits": return t("rs.phaseEdits");
    case "verify": return t("rs.phaseVerify", { done: fmtInt(p.done), total: fmtInt(p.total) });
  }
}

/** Errore del ripristino come testo (alcuni codici hanno un senso proprio qui). */
function restoreFail(e: unknown): string {
  const s = errorText(e);
  if (s === "missing" || s === "bad_marker") return t("rs.notFound");
  if (s === "not_empty") return t("rs.notEmpty");
  return failText(e);
}

/** Procedura di ripristino aperta (una alla volta). */
let wizardOpen = false;

/**
 * Procedura guidata di ripristino da una copia di sicurezza cifrata o su
 * S3, in una cartella nuova. `dests`: destinazioni già configurate (con la
 * libreria aperta). Restituisce il percorso della libreria ripristinata, o
 * `null` se non si è arrivati in fondo.
 */

export async function restoreWizard(dests: BackupDest[] = []): Promise<string | null> {
  // Una procedura alla volta (menu e pulsanti possono richiamarla).
  if (wizardOpen) return null;
  wizardOpen = true;
  try {
    return await restoreSteps(dests);
  } finally {
    wizardOpen = false;
    // La chiave sbloccata non resta in memoria oltre la procedura.
    void api.backupRestoreForget().catch(() => {});
  }
}

async function restoreSteps(dests: BackupDest[]): Promise<string | null> {
  // 1. Da dove.
  const remotes = dests.filter((d) => d.kind !== "folder");
  const choices = [
    ...remotes.map((d) => ({ label: d.name, from: { dest: d.id } as RestoreFrom })),
    { label: t("rs.fromFolder"), from: { kind: "folder-encrypted" } as RestoreFrom },
    { label: t("rs.fromS3"), from: { kind: "s3" } as RestoreFrom },
  ];
  const i = await dialog.choose(t("rs.title"), t("rs.chooseSource"), [
    ...choices.map((c, k) => ({ label: c.label, primary: k === 0 })),
    { label: t("common.cancel") },
  ]);
  if (i < 0 || i >= choices.length) return null;
  const from = { ...choices[i].from };
  if (from.kind === "folder-encrypted") {
    const sel = await open({ directory: true, title: t("rs.pickSource") }).catch(() => null);
    if (typeof sel !== "string") return null;
    from.path = sel;
  }

  // 2. Connessione (S3) e password o chiave di recupero.
  const s3 = from.kind === "s3" ? s3Fields() : null;
  const pw = h("input", { class: "dlg-input", type: "password", autocomplete: "current-password", spellcheck: false });
  let keyFile: string | null = null;
  const keyLabel = h("span", { class: "muted" });
  const keyBtn = h("button", { class: "btn", type: "button", onclick: async () => {
    const f = await open({ title: t("rs.pickKey"), filters: [{ name: "txt", extensions: ["txt"] }] }).catch(() => null);
    if (typeof f !== "string") return;
    keyFile = f;
    keyLabel.textContent = f;
    pw.value = "";
  } }, t("rs.useKey"));
  let summary: RestoreSummary | null = null;
  const opened = await formDialog(t("rs.title"), t("rs.unlockMsg"), [
    ...(s3?.nodes ?? []),
    field(t("rs.password"), pw),
    h("div", { class: "row" }, keyBtn, keyLabel),
  ], async () => {
    const req: RestoreFrom = { ...from };
    if (s3) {
      const c = s3.read();
      if ("error" in c) return c.error;
      req.s3 = c.cfg;
      req.s3Secret = c.secret;
    }
    if (pw.value) req.password = pw.value;
    else if (keyFile) req.recoveryFile = keyFile;
    try {
      summary = await api.backupRestoreOpen(req);
      return null;
    } catch (e) { return restoreFail(e); }
  }, t("rs.next"));
  const sum = summary as RestoreSummary | null;
  if (!opened || !sum) return null;

  // 3. Cosa c'è, e dove metterlo.
  const lines = [
    t(sum.encrypted ? "rs.encrypted" : "rs.notEncrypted"),
    t("rs.summaryWhen", { when: fmtFull(sum.updated_at) }),
    t("rs.summarySize", { count: fmtInt(sum.objects), size: formatBytes(sum.bytes) }),
  ];
  const go = await dialog.custom<boolean>({
    title: t("rs.title"),
    message: t("rs.targetMsg"),
    body: [
      ...lines.map((l) => h("p", {}, l)),
      sum.complete ? null : h("p", { class: "danger-text" }, t("rs.incomplete")),
    ],
    buttons: [{ label: t("common.cancel"), value: false }, { label: t("rs.pickTarget"), value: true, primary: true }],
    cancel: false,
  });
  if (!go) return null;
  const folder = await open({ directory: true, title: t("rs.pickTarget") }).catch(() => null);
  if (typeof folder !== "string") return null;

  // 4. Ripristino, con avanzamento e annullamento.
  const line = h("p", { role: "status", "aria-live": "polite" }, t("rs.phaseCatalog"));
  const cancelBtn = h("button", { class: "btn" }, t("common.cancel"));
  let closeProgress: (v: null) => void = () => {};
  const stop = () => {
    if (cancelBtn.disabled) return;
    cancelBtn.disabled = true;
    line.textContent = t("rs.cancelling");
    // Se l'annullamento non arriva, il pulsante torna attivo.
    api.backupRestoreCancel().catch((e) => {
      cancelBtn.disabled = false;
      line.textContent = errorText(e);
    });
  };
  const shown = dialog.custom<null>((close) => {
    closeProgress = close;
    cancelBtn.addEventListener("click", stop);
    // Esc e il clic fuori annullano il ripristino: la finestra si chiude
    // quando il ripristino si è davvero fermato.
    return { title: t("rs.title"), body: [line], buttons: [cancelBtn], cancel: null, enter: () => undefined, escape: () => { stop(); return false; } };
  });
  // L'ascolto parte prima del ripristino: nessun avanzamento perso.
  const un = await api.onRestoreProgress((p) => { if (!cancelBtn.disabled) line.textContent = restoreLine(p); }).catch(() => null);
  let done: RestoreDone;
  try {
    done = await api.backupRestoreRun(folder);
  } catch (e) {
    closeProgress(null);
    await shown;
    await dialog.alert(t("rs.failed"), restoreFail(e));
    return null;
  } finally {
    un?.();
  }
  closeProgress(null);
  await shown;

  // 5. Resoconto.
  const r = done.report;
  if (r.cancelled) {
    await dialog.alert(t("rs.cancelled"), t("rs.resumeMsg", { path: done.path }));
    return null;
  }
  if (r.failed.length) {
    await dialog.alert(t("rs.failed"), `${t("rs.someFailed", { count: r.failed.length })} ${t("rs.resumeMsg", { path: done.path })}`);
    return null;
  }
  const report = [
    t("rs.doneCount", { count: fmtInt(r.originals) }),
    r.missing ? t("rs.doneMissing", { count: r.missing }) : "",
    r.skipped ? t("rs.doneSkipped", { count: r.skipped }) : "",
  ].filter(Boolean).join(" ");
  const openIt = await dialog.confirm(t("rs.done"), `${report}\n${done.path}`, t("rs.open"));
  return openIt ? done.path : null;
}

/** Chi apre una libreria ripristinata (impostato da main). */
let restoreOpener: ((path: string) => void) | null = null;
export function setRestoreOpener(f: (path: string) => void): void { restoreOpener = f; }

/** Opzioni → Copia di sicurezza… */
export async function backupDialog(): Promise<void> {
  const list = h("ul", { class: "backup-list bk-list", "aria-label": t("bk.title") });
  /** Destinazioni mostrate (per la procedura di ripristino). */
  let current: BackupDest[] = [];
  const render = (dests: BackupDest[]) => {
    current = dests;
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
  // Il risultato si mostra sempre (vedi `add`).
  const shown = (d: BackupDest[]) => { ++seq; render(d); };
  const addEncBtn = h("button", { class: "btn", onclick: () => void addEncryptedFolder(shown) }, t("bk.addEncrypted"));
  const addS3Btn = h("button", { class: "btn", onclick: () => void addS3(shown) }, t("bk.addS3"));
  const restoreBtn = h("button", { class: "btn", onclick: async () => {
    const path = await restoreWizard(current);
    if (path) restoreOpener?.(path);
  } }, t("rs.button"));
  await dialog.custom<null>({
    title: t("bk.title"),
    message: t("bk.intro"),
    cls: "wide",
    body: [list, h("div", { class: "row bk-actions" }, addBtn, addEncBtn, addS3Btn, restoreBtn)],
    buttons: [{ label: t("common.close"), value: null, primary: true }],
    cancel: null,
    onClose: () => { un.then((f) => f()).catch(() => {}); },
  });
}
