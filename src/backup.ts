// Backup: list of destinations with their status, adding a folder or a
// disk, an encrypted folder or an S3 bucket, actions (back up now, pause,
// remove) and confirmations requested by the engine (take over, pending
// deletions). Passwords and keys only go to Rust, which keeps them in the
// system keychain: no command returns them.
import { open } from "@tauri-apps/plugin-dialog";
import { api, h, fmtInt, fmtFull, formatBytes, type BackupDest, type BackupProgress, type NewRemote, type RestoreDone, type RestoreFrom, type RestoreProgress, type RestoreSummary, type S3Config } from "./api";
import { dialog } from "./dialog";
import { errorText } from "./errors";
import { locale, t } from "./i18n";

let whenFmt: Intl.DateTimeFormat | undefined;
/** Local date and time of a UTC instant (seconds). */
const fmtWhen = (ts: number) =>
  (whenFmt ??= new Intl.DateTimeFormat(locale, { dateStyle: "medium", timeStyle: "short" })).format(new Date(ts * 1000));

/** Engine errors with their own code (see photobackup::BackupError
 * and RunEnd): translated text. The others are system messages. */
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

/** Minimum backup password length (as in photobackup::crypto). */
const MIN_PASSWORD = 10;

function errorLine(e: string): string {
  // hasOwnProperty and not Object.hasOwn: non-updated WebKit on macOS 11-12.
  return Object.prototype.hasOwnProperty.call(ERROR_KEYS, e) ? t(ERROR_KEYS[e as keyof typeof ERROR_KEYS]) : t("bk.lastError", { error: e });
}

/** Progress text of a run (sidebar). */
export function progressLine(p: BackupProgress): string {
  switch (p.phase) {
    case "snapshot": return t("bk.phaseSnapshot");
    case "originals": return t("bk.phaseOriginals", { done: fmtInt(p.done), total: fmtInt(p.total) });
    case "edits": return t("bk.phaseEdits");
    case "finish": return t("bk.phaseFinish");
    case "cleanup": return t("bk.phaseCleanup");
  }
}

/** Warning for destinations not backed up for too long (sidebar), or "". */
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
  // If the change fails, the reloaded list puts the checkbox back as it was.
  cloud.addEventListener("change", () => refresh(api.backupSetCloud(d.id, cloud.checked), true));
  /** Button with the destination name for screen readers (rows repeat). */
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
        // Only "start over": it does not count as taking over from another installation.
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
      // Same `data-action` for "Back up now" and "Stop": focus stays on the
      // button when one becomes the other.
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
    // Only folders can live in a cloud-synced folder.
    d.kind === "s3" ? "" : h("label", { class: "check" }, cloud, t("bk.cloud")),
    h("div", { class: "row bk-actions" }, ...actions),
  );
}

/** Labeled field for dialogs. */
function field(label: string, input: HTMLElement): HTMLElement {
  return h("label", { class: "field" }, label, input);
}

/** Password fields of an encrypted backup (twice, plus the acknowledgement
 * checkbox); `read` returns the password or an error message. */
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
      // Length in characters as in Rust (not in UTF-16 units).
      if ([...pw.value].length < MIN_PASSWORD) return { error: t("bk.passwordShort", { count: MIN_PASSWORD }) };
      if (pw.value !== pw2.value) return { error: t("bk.passwordMismatch") };
      if (!ack.checked) return { error: t("bk.passwordAckNeeded") };
      return { password: pw.value };
    },
  };
}

/** Dialog with a form: `submit` returns an error message to show (the
 * dialog stays open) or `null` if it succeeded. Enter confirms; Esc and
 * clicking outside do not close it during the operation. On close the
 * password fields are cleared. */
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

/** A command's error as text for the dialog. */
function failText(e: unknown): string {
  const s = errorText(e);
  return Object.prototype.hasOwnProperty.call(ERROR_KEYS, s) ? errorLine(s) : s;
}

/** Options → Backup → encrypted folder. */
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

/** Known S3 services: endpoint (with `{region}`), default region, addressing style. */
const S3_PRESETS: Record<string, { endpoint: string; region: string; path: boolean }> = {
  aws: { endpoint: "https://s3.{region}.amazonaws.com", region: "eu-central-1", path: false },
  b2: { endpoint: "https://s3.{region}.backblazeb2.com", region: "eu-central-003", path: false },
  r2: { endpoint: "", region: "auto", path: true },
  wasabi: { endpoint: "https://s3.{region}.wasabisys.com", region: "eu-central-1", path: false },
  other: { endpoint: "", region: "us-east-1", path: true },
};

/** Fields of an S3 destination (with presets for known services). */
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
  // The endpoint follows the region until the user changes it by hand.
  let endpointTouched = false;
  const fill = () => {
    const p = S3_PRESETS[service.value];
    if (!endpointTouched) endpoint.value = p.endpoint.replace("{region}", region.value.trim() || p.region);
    // R2: the endpoint contains the account id, only as an example.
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

/** Options → Backup → S3. */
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
    // List from before, to recognize the new one; if unreadable, no warning.
    const before = await api.backupDestinations().then((l) => new Set(l.map((x) => x.id)), () => null);
    try {
      added = await api.backupAddRemote(req);
      render(added);
    } catch (e) { return failText(e); }
    // Bucket without deletion protection: warn (does not block).
    const d = before ? added.find((x) => x.kind === "s3" && !before.has(x.id)) : undefined;
    if (d && (await api.backupS3Protection(d.id).catch(() => null)) === false) {
      void dialog.alert(t("bk.s3UnprotectedQ"), t("bk.s3UnprotectedMsg"));
    }
    return null;
  });
}

// ---------- Restore ----------

/** Text of a restore phase. */
function restoreLine(p: RestoreProgress): string {
  switch (p.phase) {
    case "catalog": return t("rs.phaseCatalog");
    case "originals": return t("rs.phaseOriginals", { done: fmtInt(p.done), total: fmtInt(p.total), size: formatBytes(p.bytes) });
    case "edits": return t("rs.phaseEdits");
    case "verify": return t("rs.phaseVerify", { done: fmtInt(p.done), total: fmtInt(p.total) });
  }
}

/** Restore error as text (some codes have their own meaning here). */
function restoreFail(e: unknown): string {
  const s = errorText(e);
  if (s === "missing" || s === "bad_marker") return t("rs.notFound");
  if (s === "not_empty") return t("rs.notEmpty");
  return failText(e);
}

/** Restore wizard open (one at a time). */
let wizardOpen = false;

/**
 * Wizard to restore from an encrypted or S3 backup into a new folder.
 * `dests`: destinations already configured (with the library open).
 * Returns the path of the restored library, or `null` if it did not get
 * to the end.
 */

export async function restoreWizard(dests: BackupDest[] = []): Promise<string | null> {
  // One wizard at a time (menus and buttons can invoke it again).
  if (wizardOpen) return null;
  wizardOpen = true;
  try {
    return await restoreSteps(dests);
  } finally {
    wizardOpen = false;
    // The unlocked key does not stay in memory beyond the wizard.
    void api.backupRestoreForget().catch(() => {});
  }
}

async function restoreSteps(dests: BackupDest[]): Promise<string | null> {
  // 1. From where.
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

  // 2. Connection (S3) and password or recovery key.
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

  // 3. What is there, and where to put it.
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

  // 4. Restore, with progress and cancellation.
  const line = h("p", { role: "status", "aria-live": "polite" }, t("rs.phaseCatalog"));
  const cancelBtn = h("button", { class: "btn" }, t("common.cancel"));
  let closeProgress: (v: null) => void = () => {};
  const stop = () => {
    if (cancelBtn.disabled) return;
    cancelBtn.disabled = true;
    line.textContent = t("rs.cancelling");
    // If the cancellation does not get through, the button becomes active again.
    api.backupRestoreCancel().catch((e) => {
      cancelBtn.disabled = false;
      line.textContent = errorText(e);
    });
  };
  const shown = dialog.custom<null>((close) => {
    closeProgress = close;
    cancelBtn.addEventListener("click", stop);
    // Esc and clicking outside cancel the restore: the dialog closes when
    // the restore has really stopped.
    return { title: t("rs.title"), body: [line], buttons: [cancelBtn], cancel: null, enter: () => undefined, escape: () => { stop(); return false; } };
  });
  // Listening starts before the restore: no progress is lost.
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

  // 5. Report.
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

/** Who opens a restored library (set by main). */
let restoreOpener: ((path: string) => void) | null = null;
export function setRestoreOpener(f: (path: string) => void): void { restoreOpener = f; }

/** Options → Backup… */
export async function backupDialog(): Promise<void> {
  const list = h("ul", { class: "backup-list bk-list", "aria-label": t("bk.title") });
  /** Destinations shown (for the restore wizard). */
  let current: BackupDest[] = [];
  const render = (dests: BackupDest[]) => {
    current = dests;
    // Focus stays on the same button of the same destination even when the
    // list is redrawn (the status changes often during a run).
    const active = document.activeElement as HTMLElement | null;
    const dest = active?.closest<HTMLElement>("[data-dest]")?.dataset.dest;
    const action = active?.dataset.action;
    list.replaceChildren(...(dests.length
      ? dests.map((d) => destRow(d, refresh))
      : [h("li", { class: "muted" }, t("bk.none"))]));
    if (dest && action && !list.contains(document.activeElement)) {
      // The same control; if gone, the first one of the same row or of the
      // list (destination removed): focus does not go back to the start.
      const row = list.querySelector<HTMLElement>(`[data-dest="${CSS.escape(dest)}"]`);
      (row?.querySelector<HTMLElement>(`[data-action="${CSS.escape(action)}"]`)
        ?? row?.querySelector<HTMLElement>("[data-action]")
        ?? list.querySelector<HTMLElement>("[data-action]")
        ?? addBtn).focus();
    }
  };
  // Only the most recent response counts: requests finished out of order do
  // not bring back an old list. `reload`: after an error, reload the status.
  let seq = 0;
  const refresh = (p: Promise<BackupDest[]>, reload = false) => {
    const n = ++seq;
    p.then((d) => { if (n === seq) render(d); }).catch((e) => {
      void dialog.alert(t("common.opFailed"), errorText(e));
      if (reload) refresh(api.backupDestinations());
    });
  };
  refresh(api.backupDestinations());
  // The status changes by itself (run started or finished, disk connected).
  const un = api.onBackupStatus(() => refresh(api.backupDestinations()));
  const add = async () => {
    let sel: string | string[] | null;
    try { sel = await open({ directory: true, title: t("bk.pickFolder") }); } catch (e) { return dialog.alert(t("bk.addFailed"), errorText(e)); }
    if (typeof sel !== "string") return;
    // The result is always shown: a refresh started meanwhile may have read
    // the list before the addition.
    ++seq;
    try { render(await api.backupAddFolder(sel)); } catch (e) { void dialog.alert(t("bk.addFailed"), errorText(e)); }
  };
  const addBtn = h("button", { class: "btn", onclick: () => void add() }, t("bk.addFolder"));
  // The result is always shown (see `add`).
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
