// Full-screen viewer: photo/video/Live Photo, info panel,
// basic editing (WebGL) and opening in external RAW editors.
import { api, media, h, fmtFull, fmtDuration, formatBytes, fmtShot, fmtDec, fmtCoords, keyCode, type AssetDetail, type Editor } from "./api";
import { icon } from "./icons";
import { dialog } from "./dialog";
import { errorText } from "./errors";
import { t, type Key } from "./i18n";
import { askDate } from "./dates";
import { GlRenderer, DEFAULT_ADJ, FULL_CROP, SLIDERS, AUTO_KEYS, parseAdj, isIdentity, cloneAdj, type Adjustments } from "./editor";

/** What changed in an item while it was open (to update the grid). */
export type ChangeKind = "fav" | "trash" | "edit" | "date" | "other";

/** Preloaded item: details and already decoded image. */
interface Entry {
  detailP: Promise<AssetDetail>;
  detail?: AssetDetail;
  imgP: Promise<HTMLImageElement | null>;
  img?: HTMLImageElement;
  ready: boolean;
}

/** Wait after the last held-down key before loading the full photo. */
const REPEAT_SETTLE_MS = 120;

/** Aspect ratios offered for cropping (width/height; 0 = free). The "edit.*" labels are translation keys. */
const RATIOS: [string, number | "orig"][] = [["edit.ratioFree", 0], ["edit.ratioOriginal", "orig"], ["edit.ratioSquare", 1], ["4:3", 4 / 3], ["3:2", 3 / 2], ["16:9", 16 / 9], ["3:4", 3 / 4], ["9:16", 9 / 16]];

export class Viewer {
  readonly el: HTMLDivElement;
  private stage: HTMLDivElement;
  private title: HTMLDivElement;
  private side: HTMLDivElement;
  private favBtn: HTMLButtonElement;
  private editBtn: HTMLButtonElement;
  private announceFrame = 0;
  private trashBtn: HTMLButtonElement;
  private shareBtn: HTMLButtonElement;
  /** Share being prepared (a RAW to develop can take seconds). */
  private sharing = false;
  /** Opened from the trash: no "Delete" (restore or delete from the grid). */
  private inTrash = false;
  private trashing = false;
  private closing = false;
  private ids: number[] = [];
  private index = 0;
  private cur?: AssetDetail;
  private mode: "none" | "info" | "edit" = "none";
  private gl?: GlRenderer;
  private adj: Adjustments = cloneAdj(DEFAULT_ADJ);
  /** Light and color before auto enhance: if set, it is active and a click removes it. */
  private autoPrev: Pick<Adjustments, (typeof AUTO_KEYS)[number]> | null = null;
  /** Persistent live region for announcements (auto enhance). */
  private status: HTMLElement;
  /** Items for which auto enhance is being computed. */
  private autoBusy = new Set<number>();
  /** Crop sub-mode: the whole photo is shown with the frame on top. */
  private cropping = false;
  private cropRatio: number | "orig" = 0;
  private cropBox?: HTMLDivElement;
  // Viewer zoom (outside editing).
  private zoom = 1;
  private panX = 0;
  private panY = 0;
  private editors: Editor[] = [];
  private loadToken = 0;
  private cache = new Map<number, Entry>();
  /** Browsing direction: one extra photo is preloaded on that side. */
  private dir: 1 | -1 = 1;
  private fullTimer = 0;
  private wheelTimer = 0;
  private changes = new Map<number, Set<ChangeKind>>();
  onClose: (changes: Map<number, Set<ChangeKind>>) => void = () => {};
  onShowOnMap: (lat: number, lon: number) => void = () => {};
  /** Data already known from the grid (date, version) to show something right away. */
  peek: (id: number) => { takenAt: number; ver: number } | null = () => null;

  constructor() {
    this.title = h("div", { class: "v-title", id: "v-title" });
    this.favBtn = h("button", { class: "icon-btn", title: t("v.favorite"), "aria-pressed": "false", onclick: () => this.toggleFav() }, icon("heart"));
    this.trashBtn = h("button", { class: "icon-btn", title: t("common.delete"), onclick: () => this.trash() }, icon("trash"));
    this.editBtn = h("button", { class: "btn", title: t("v.editTip"), "aria-keyshortcuts": "E", onclick: () => this.toggleEdit() }, t("v.edit"));
    this.shareBtn = h("button", { class: "icon-btn", title: t("v.share"), "aria-label": t("v.share"), onclick: () => this.share() }, icon("share"));
    const top = h("div", { class: "v-top", "data-tauri-drag-region": "" },
      h("button", { class: "icon-btn back", title: t("v.back"), onclick: () => this.close() }, icon("back"), t("nav.library")),
      this.title,
      h("div", { class: "v-actions" },
        this.shareBtn,
        this.favBtn,
        h("button", { class: "icon-btn", title: t("v.info"), onclick: () => this.setMode(this.mode === "info" ? "none" : "info") }, icon("info")),
        this.editBtn,
        this.trashBtn,
      ),
    );
    this.stage = h("div", { class: "v-stage" });
    this.side = h("div", { class: "v-side" });
    // Live region that stays in the DOM (outside the side panel, which is
    // rebuilt): only a text change on an existing region is announced reliably.
    this.status = h("span", { class: "sr-only", role: "status", "aria-live": "polite" });
    const editWhy = h("span", { class: "sr-only", id: "v-edit-why" }, t("edit.noVideo"));
    const prev = h("button", { class: "v-nav left", "aria-label": t("v.prev"), onclick: () => this.go(-1) }, icon("back", 26));
    const next = h("button", { class: "v-nav right", "aria-label": t("v.next"), onclick: () => this.go(1) }, icon("back", 26));
    // Modal window for screen readers: the name is the title (date and file).
    this.el = h("div", { class: "viewer hidden", role: "dialog", "aria-modal": "true", "aria-labelledby": "v-title", tabindex: "-1" }, top, h("div", { class: "v-body" }, h("div", { class: "v-main" }, this.stage, prev, next), this.side), this.status, editWhy);
    // Capture phase: when the viewer is open, keys do not
    // reach the grid underneath.
    window.addEventListener("keydown", (e) => this.onKey(e), true);
    window.addEventListener("resize", () => this.placeCropBox());
    this.setupZoom();
    api.externalEditors().then((e) => (this.editors = e)).catch(() => {});
  }

  get isOpen() { return !this.el.classList.contains("hidden"); }

  open(ids: readonly number[], index: number, opts: { inTrash?: boolean } = {}) {
    // Copy: deleting from the viewer must not touch the grid's list.
    this.ids = ids.slice();
    this.index = index;
    this.cur = undefined;
    this.inTrash = opts.inTrash ?? false;
    this.trashBtn.hidden = this.inTrash;
    this.dir = 1;
    this.changes = new Map();
    this.dropCache();
    this.el.classList.remove("hidden");
    this.setBackgroundInert(true);
    this.el.focus();
    this.load();
  }

  /** Elements made inert on open: on close only they are restored. */
  private madeInert: HTMLElement[] = [];

  /**
   * The rest of the app under the viewer: neither keyboard nor screen
   * readers reach it. Running jobs (Stop button) and warnings stay
   * active; an element already inert for other reasons stays as it was.
   */
  private setBackgroundInert(on: boolean) {
    if (!on) {
      for (const el of this.madeInert) el.inert = false;
      this.madeInert = [];
      return;
    }
    for (const c of this.el.parentElement?.children ?? []) {
      const el = c as HTMLElement;
      if (el === this.el || el.inert || el.matches(".panels, .warnings, .live-region")) continue;
      el.inert = true;
      this.madeInert.push(el);
    }
  }

  /** Closes the viewer; if the edits cannot be saved it stays open (they are not lost). */
  async close() {
    if (this.closing || !this.isOpen) return;
    this.closing = true;
    try {
      if (this.mode === "edit" && !(await this.saveEdit())) return;
    } finally {
      this.closing = false;
    }
    if (!this.isOpen) return;
    this.loadToken++; // cancels the loads in progress
    clearTimeout(this.fullTimer);
    this.el.classList.add("hidden");
    this.setBackgroundInert(false);
    clearTimeout(this.liveTimer);
    this.live.textContent = "";
    this.clearStage();
    this.gl?.release();
    this.setMode("none");
    this.dropCache();
    this.onClose(this.changes);
  }

  private mark(id: number, kind: ChangeKind) {
    let k = this.changes.get(id);
    if (!k) this.changes.set(id, (k = new Set()));
    k.add(kind);
  }

  /** Empties the stage, really stopping videos (otherwise they keep downloading). */
  private clearStage(...nodes: Node[]) {
    for (const v of this.stage.querySelectorAll("video")) stopVideo(v);
    this.stage.replaceChildren(...nodes);
  }

  // ---------- Preloading ----------

  /** Details and decoded image of an item: a single request per photo. */
  private entry(id: number): Entry {
    const old = this.cache.get(id);
    if (old) return old;
    const detailP = api.asset(id);
    const e: Entry = { detailP, imgP: Promise.resolve(null), ready: false };
    e.imgP = detailP.then(async (d) => {
      e.detail = d;
      if (d.kind === "video") { e.ready = true; return null; }
      const img = h("img", { crossOrigin: "anonymous", draggable: "false", alt: altText(d) });
      img.decoding = "async";
      img.src = media.view(d.id, d.edited_hash ?? "");
      e.img = img;
      try { await img.decode(); } catch { /* naturalWidth stays 0: handled by whoever shows it */ }
      e.ready = true;
      return img;
    });
    // On error, retry at the next request.
    e.imgP.catch(() => { if (this.cache.get(id) === e) this.cache.delete(id); });
    this.cache.set(id, e);
    return e;
  }

  /** Keeps in memory the current photo, its neighbors and one more in the browsing direction. */
  private prefetch() {
    const want = new Set<number>();
    for (const d of [0, -1, 1, 2 * this.dir]) {
      const id = this.ids[this.index + d];
      if (id !== undefined) want.add(id);
    }
    for (const [id, e] of this.cache) {
      if (want.has(id)) continue;
      // Download no longer needed: stop it.
      if (e.img && !e.img.isConnected) e.img.removeAttribute("src");
      this.cache.delete(id);
    }
    for (const id of want) this.entry(id);
  }

  private dropCache() {
    for (const e of this.cache.values()) if (e.img && !e.img.isConnected) e.img.removeAttribute("src");
    this.cache.clear();
  }

  /** After an edit: next time everything is read again. */
  private invalidate(id: number) {
    const e = this.cache.get(id);
    if (e?.img && !e.img.isConnected) e.img.removeAttribute("src");
    this.cache.delete(id);
  }

  // ---------- Loading ----------

  private async go(d: number, repeat = false) {
    if (this.index + d < 0 || this.index + d >= this.ids.length) return;
    // Unsaved edits: stay on the photo (the error has already been shown).
    if (this.mode === "edit" && !(await this.saveEdit())) return;
    const n = this.index + d;
    if (n < 0 || n >= this.ids.length) return;
    this.index = n;
    this.dir = d > 0 ? 1 : -1;
    // Until the new photo is loaded, Delete/Favorite do not act
    // on the previous one (with the key held down only the thumbnail shows).
    this.cur = undefined;
    if (repeat && this.mode !== "edit") this.quickShow();
    else this.load();
  }

  /**
   * Key held down: only thumbnail and title, with no requests to the
   * backend; the full photo loads when browsing stops.
   */
  private quickShow() {
    clearTimeout(this.fullTimer);
    const id = this.ids[this.index];
    if (this.cache.get(id)?.ready) { this.load(); return; }
    if (!this.showPlaceholder(id)) { this.load(); return; }
    this.loadToken++;
    this.fullTimer = window.setTimeout(() => this.load(), REPEAT_SETTLE_MS);
  }

  /** Thumbnail (already in the webview cache) and date taken from the grid. */
  private showPlaceholder(id: number): boolean {
    const p = this.peek(id);
    if (!p) return false;
    this.setTitle(p.takenAt, null);
    const ph = h("img", { class: "v-ph", draggable: "false", alt: "" });
    ph.src = media.thumb(id, p.ver);
    this.clearStage(ph);
    return true;
  }

  private setTitle(takenAt: number, file: string | null) {
    this.announcePosition();
    this.title.replaceChildren(
      h("div", { class: "v-date" }, fmtFull(takenAt)),
      h("div", { class: "v-sub" }, file === null
        ? `${this.index + 1} / ${this.ids.length}`
        : t("v.position", { index: this.index + 1, total: this.ids.length, file })),
    );
  }

  /** Region announced by screen readers: "n of N", after a short pause (key held down). */
  private live = h("div", { class: "live-region sr-only", role: "status", "aria-live": "polite", "aria-atomic": "true" });
  private liveTimer = 0;
  private announcePosition() {
    clearTimeout(this.liveTimer);
    if (!this.live.isConnected) document.body.append(this.live);
    this.liveTimer = window.setTimeout(() => {
      this.live.textContent = t("v.positionShort", { index: this.index + 1, total: this.ids.length });
    }, 400);
  }

  private async load() {
    clearTimeout(this.fullTimer);
    const token = ++this.loadToken;
    try {
      await this.loadInner(token);
    } catch (e) {
      if (token === this.loadToken) this.clearStage(h("div", { class: "v-error" }, t("v.openFailed", { error: errorText(e) })));
    }
  }

  private async loadInner(token: number) {
    const id = this.ids[this.index];
    const ent = this.entry(id);
    this.prefetch();
    // Until the photo is decoded the enlarged thumbnail is shown
    // (the previous photo does not stay on screen with the wrong title).
    if (!ent.ready) this.showPlaceholder(id);
    const a = ent.detail ?? await ent.detailP;
    if (token !== this.loadToken) return;
    this.cur = a;
    this.adj = parseAdj(a.adjustments) ?? cloneAdj(DEFAULT_ADJ);
    this.autoPrev = null;
    this.cropping = false;
    this.resetZoom();
    this.setTitle(a.taken_at, a.filename);
    this.paintFav(a.favorite);
    this.paintEdit(a.kind === "video");

    if (a.kind === "video") {
      const v = h("video", { src: media.video(a.id), controls: true, autoplay: true, playsInline: true });
      this.clearStage(v);
    } else {
      const img = await ent.imgP;
      if (token !== this.loadToken) return;
      if (!img || !img.naturalWidth) {
        this.invalidate(id);
        this.clearStage(h("div", { class: "v-error" }, t("v.undecodable")));
      } else if ((!isIdentity(this.adj) || this.mode === "edit") && this.ensureGl()) {
        this.gl!.setImage(img, this.textureLimit());
        this.drawGl();
        this.clearStage(this.gl!.canvas);
        if (this.cropping) this.showCropBox();
      } else {
        img.style.transform = "";
        this.clearStage(img);
      }
      if (a.live_video_id) this.addLive(a.live_video_id);
    }
    this.renderSide();
  }

  /** Usable long side for the edit texture: the stage in real pixels, with headroom for zoom. */
  private textureLimit(): number {
    const r = this.stage.getBoundingClientRect();
    return Math.max(r.width, r.height, 800) * devicePixelRatio * 2;
  }

  private addLive(videoId: number) {
    const badge = h("button", { class: "live-badge", title: t("v.liveHold"), "aria-label": t("v.liveLabel") }, icon("live", 14), "LIVE");
    let video: HTMLVideoElement | null = null;
    const play = () => {
      if (video) return;
      video = h("video", { src: media.video(videoId), autoplay: true, muted: false, playsInline: true, class: "live-video" });
      video.addEventListener("ended", stop);
      this.stage.append(video);
    };
    const stop = () => { if (video) { stopVideo(video); video.remove(); } video = null; };
    badge.addEventListener("mousedown", play);
    badge.addEventListener("mouseup", stop);
    badge.addEventListener("mouseleave", stop);
    // From the keyboard as with the mouse: Enter or Space held down.
    const isPlayKey = (e: KeyboardEvent) => e.key === "Enter" || e.key === " ";
    badge.addEventListener("keydown", (e) => { if (isPlayKey(e)) { e.preventDefault(); if (!e.repeat) play(); } });
    badge.addEventListener("keyup", (e) => { if (isPlayKey(e)) { e.preventDefault(); stop(); } });
    badge.addEventListener("blur", stop);
    this.stage.append(badge);
  }

  /** WebGL renderer, or `null` if the system does not support WebGL2. */
  private ensureGl(): GlRenderer | null {
    if (!this.gl) {
      try { this.gl = new GlRenderer(); } catch { return null; }
    }
    return this.gl;
  }

  /** Redraws at most once per frame (dragged sliders). */
  private renderRaf = 0;
  private redraw() {
    if (this.renderRaf) return;
    this.renderRaf = requestAnimationFrame(() => { this.renderRaf = 0; this.drawGl(); });
  }

  /** Draws with the adjustments; while cropping it shows the whole photo. */
  private drawGl() {
    this.gl?.render(this.adj, this.cropping ? null : this.adj.crop);
    if (this.cropping) requestAnimationFrame(() => this.placeCropBox());
  }

  /** Opens or closes the editor. Videos cannot be edited: the button explains why. */
  private toggleEdit() {
    if (this.mode !== "edit" && this.cur?.kind === "video") { this.announce(t("edit.noVideo")); return; }
    this.setMode(this.mode === "edit" ? "none" : "edit");
  }

  /** On a video the button stays focusable (aria-disabled) and its tooltip says why. */
  private paintEdit(video: boolean) {
    this.editBtn.setAttribute("aria-disabled", String(video));
    this.editBtn.title = video ? t("edit.noVideo") : t("v.editTip");
    // The tooltip is not read on focus by every screen reader: the reason is
    // also its description.
    if (video) this.editBtn.setAttribute("aria-describedby", "v-edit-why");
    else this.editBtn.removeAttribute("aria-describedby");
  }

  private setMode(m: "none" | "info" | "edit") {
    if (this.mode === "edit" && m !== "edit") { this.endCrop(); void this.saveEdit(); }
    this.resetZoom();
    this.mode = m;
    this.el.classList.toggle("with-side", m !== "none");
    // The photo is already in memory: reuse it (moves to the WebGL canvas) without downloading it again.
    if (m === "edit" && this.cur && this.cur.kind !== "video") this.load();
    else this.renderSide();
  }

  /** Faces recognized in the photo: click to give or fix the name. */
  private async renderFaces(id: number, box: HTMLElement) {
    const faces = await api.assetFaces(id).catch(() => []);
    if (!faces.length || this.cur?.id !== id) return;
    const chips = faces.map((f) => {
      const name = f.name ?? t("person.who");
      const chip = h("button", { class: `face-chip${f.name ? "" : " unknown"}`, title: f.name ? t("face.rename") : t("face.name") },
        h("img", { src: media.face(f.id), alt: "" }), h("span", {}, name));
      chip.addEventListener("click", async () => {
        const v = await dialog.prompt(f.name ? t("face.whoIsThis") : t("person.who"), f.name ?? "", { placeholder: t("common.namePlaceholder"), ok: t("common.save"),
          message: f.name ? t("face.renameHint") : t("face.nameHint") });
        if (v === null) return;
        try {
          const n = v.trim();
          if (!n) await api.setFacePerson(f.id, null);
          else if (f.person_id !== null && !f.name) await api.namePerson(f.person_id, n);
          else await api.setFacePerson(f.id, null, n);
          this.mark(id, "other");
        } catch (e) { void dialog.alert(t("common.opFailed"), errorText(e)); }
        this.renderFaces(id, box);
      });
      return chip;
    });
    box.replaceChildren(h("h4", {}, t("nav.people")), h("div", { class: "face-chips" }, ...chips));
  }

  private renderSide() {
    const a = this.cur;
    if (!a || this.mode === "none") { this.side.replaceChildren(); return; }
    if (this.mode === "info") {
      const saved = a.orig_size > 0 ? Math.round(100 * (1 - a.stored_size / a.orig_size)) : 0;
      // Title and caption: saved when leaving the field.
      const title = h("input", { class: "side-title", value: a.title ?? "", placeholder: t("info.titlePh"), spellcheck: false });
      const caption = h("textarea", { class: "side-caption", placeholder: t("info.captionPh"), rows: 2 }, a.caption ?? "");
      const saveText = async () => {
        const ti = title.value.trim() || null, c = caption.value.trim() || null;
        if (ti === (a.title ?? null) && c === (a.caption ?? null)) return;
        try { await api.setText(a.id, ti, c); a.title = ti; a.caption = c; this.mark(a.id, "other"); }
        catch (e) { void dialog.alert(t("info.saveFailed"), errorText(e)); }
      };
      title.addEventListener("change", saveText);
      caption.addEventListener("change", saveText);
      title.addEventListener("keydown", (e) => { if (e.key === "Enter") title.blur(); });

      const shot = h("dd", {}, fmtShot(a.shot) ?? "…");
      const rows: [string, string | Node | null][] = [
        [t("info.file"), a.filename],
        [t("info.date"), h("span", {}, fmtFull(a.taken_at), " ", h("button", { class: "link", onclick: () => this.editDate() }, t("info.edit")))],
        [t("info.camera"), [a.make, a.model].filter(Boolean).join(" ") || null],
        [t("info.lens"), a.lens],
        [t("info.shot"), a.kind === "video" ? null : shot],
        [t("info.dims"), a.width && a.height ? `${a.width} × ${a.height} (${fmtDec((a.width * a.height) / 1e6, 1)}\u00a0${t("unit.MP")})` : null],
        [t("info.duration"), a.duration_ms ? fmtDuration(a.duration_ms) : null],
        [t("info.original"), formatBytes(a.orig_size)],
        [t("info.onDisk"), `${formatBytes(a.stored_size)}${saved > 0 ? ` (−${saved}%, ${a.codec})` : ""}`],
        [t("info.version"), a.edited_hash ? t("info.editedApple") : a.has_apple_edit ? t("info.originalHasEdit") : null],
        [t("info.type"), a.screenshot ? t("info.screenshot") : null],
        [t("info.location"), a.lat != null && a.lon != null ? fmtCoords(a.lat, a.lon) : t("info.none")],
      ];
      const list = h("dl", { class: "info" });
      for (const [k, v] of rows) {
        if (!v) continue;
        list.append(h("dt", {}, k), v instanceof HTMLElement && v.tagName === "DD" ? v : h("dd", {}, v));
      }
      // Shot data: for photos imported before 0.1.2 it is read now from the file.
      if (a.kind !== "video") {
        if (a.exif_read) { if (!fmtShot(a.shot)) shot.previousElementSibling?.remove(), shot.remove(); }
        else api.shotInfo(a.id).then((si) => {
          a.shot = si; a.exif_read = true;
          const txt = fmtShot(si);
          if (txt) shot.textContent = txt; else { shot.previousElementSibling?.remove(); shot.remove(); }
        }).catch(() => { shot.previousElementSibling?.remove(); shot.remove(); });
      }
      const geo = h("div", { class: "side-actions" });
      if (a.lat != null && a.lon != null) {
        geo.append(h("button", { class: "btn", onclick: async () => {
          await this.close();
          if (!this.isOpen) this.onShowOnMap(a.lat!, a.lon!);
        } }, t("info.showOnMap")));
      }
      geo.append(h("button", { class: "btn", onclick: () => this.editLocation() }, a.lat != null ? t("info.editLocation") : t("info.addLocation")));
      if (a.has_apple_edit) {
        // Version edited in Apple Photos: can switch back to the original (and vice versa).
        const showingEdit = a.edited_hash !== null;
        geo.append(h("button", { class: "btn", onclick: async () => {
          try { await api.setUseOriginal(a.id, showingEdit); } catch (e) { void dialog.alert(t("common.opFailed"), errorText(e)); return; }
          this.mark(a.id, "edit");
          this.invalidate(a.id);
          this.load();
        } }, showingEdit ? t("info.showOriginal") : t("info.showAppleEdit")));
      }
      const people = h("div", { class: "side-people" });
      if (a.kind !== "video") this.renderFaces(a.id, people);
      this.side.replaceChildren(h("h3", {}, t("info.title")), title, caption, list, people, geo);
      return;
    }
    // Edit mode. Reached on a video only by moving from a photo with the
    // editor open: nothing to edit, the panel says so and the mode is kept.
    if (a.kind === "video") {
      this.side.replaceChildren(h("p", { class: "muted" }, t("edit.noVideo")));
      return;
    }
    const panel = h("div", { class: "edit" });
    // Auto enhance: values go into the sliders, to change at will.
    // During the computation it stays reachable (aria-disabled, not disabled),
    // so focus is not lost.
    const busy = this.autoBusy.has(a.id);
    panel.append(h("button", {
      class: `btn auto-btn${this.autoPrev ? " primary" : ""}`,
      "aria-pressed": String(!!this.autoPrev),
      "aria-disabled": busy ? "true" : null,
      "aria-busy": busy ? "true" : null,
      title: t("edit.autoHint"),
      onclick: () => void this.toggleAuto(),
    }, icon("wand", 15), t("edit.auto")));
    let group = "";
    for (const s of SLIDERS) {
      if (s.group !== group) { group = s.group; panel.append(h("h4", {}, t(s.group))); }
      const val = h("span", { class: "val" }, String(this.adj[s.key]));
      const input = h("input", { type: "range", min: String(s.min), max: String(s.max), step: String(s.step), value: String(this.adj[s.key]) });
      input.addEventListener("input", () => {
        this.adj[s.key] = parseFloat(input.value);
        val.textContent = input.value;
        this.redraw();
      });
      input.addEventListener("dblclick", () => {
        this.adj[s.key] = DEFAULT_ADJ[s.key];
        input.value = String(DEFAULT_ADJ[s.key]);
        val.textContent = input.value;
        this.drawGl();
      });
      panel.append(h("label", { class: "slider" }, h("span", {}, t(s.label)), val, input));
    }
    // Crop and straighten.
    const deg = (v: number) => `${fmtDec(v, 1)}°`;
    const angleVal = h("span", { class: "val" }, deg(this.adj.angle));
    const angle = h("input", { type: "range", min: "-45", max: "45", step: "0.1", value: String(this.adj.angle) });
    angle.addEventListener("input", () => { this.adj.angle = parseFloat(angle.value); angleVal.textContent = deg(this.adj.angle); this.redraw(); });
    angle.addEventListener("dblclick", () => { this.adj.angle = 0; angle.value = "0"; angleVal.textContent = deg(0); this.redraw(); });
    const ratios = h("div", { class: "ratio-row" });
    for (const [label, r] of RATIOS) {
      ratios.append(h("button", { class: `chip${this.cropRatio === r ? " on" : ""}`, "aria-pressed": String(this.cropRatio === r), onclick: () => { this.cropRatio = r; this.applyRatio(); this.renderSide(); } }, label.includes(".") ? t(label as Key) : label));
    }
    panel.append(
      h("h4", {}, t("edit.crop")),
      h("div", { class: "side-actions" },
        h("button", { class: `btn${this.cropping ? " primary" : ""}`, onclick: () => (this.cropping ? this.endCrop() : this.startCrop()) }, this.cropping ? t("edit.cropDone") : t("edit.cropStart")),
        h("button", { class: "btn", onclick: () => { this.adj.crop = [...FULL_CROP]; this.adj.angle = 0; this.renderSide(); this.drawGl(); } }, t("edit.cropReset"))),
      ...(this.cropping ? [ratios, h("label", { class: "slider" }, h("span", {}, t("edit.straighten")), angleVal, angle)] : []),
    );
    panel.append(
      h("h4", {}, t("edit.geometry")),
      h("div", { class: "side-actions" },
        h("button", { class: "btn", onclick: () => this.rotate(270) }, icon("rotL", 15), t("edit.rotate")),
        h("button", { class: "btn", onclick: () => this.rotate(90) }, icon("rotR", 15), t("edit.rotate")),
        h("button", { class: "btn", onclick: () => { this.adj.flip = !this.adj.flip; const [x, y, w, hh] = this.adj.crop; this.adj.crop = [1 - x - w, y, w, hh]; this.adj.angle = -this.adj.angle; this.drawGl(); } }, icon("flip", 15), t("edit.flip")),
      ),
      h("div", { class: "side-actions" },
        h("button", { class: "btn", onclick: () => { this.adj = cloneAdj(DEFAULT_ADJ); this.autoPrev = null; this.renderSide(); this.drawGl(); } }, t("edit.revert")),
        h("button", { class: "btn primary", onclick: () => this.setMode("none") }, t("edit.done")),
      ),
    );
    if (a.kind === "raw") {
      panel.append(h("p", { class: "hint" }, t("edit.rawHint")));
    }
    if (this.editors.length) {
      const ext = h("div", { class: "side-actions" });
      for (const ed of this.editors) {
        ext.append(h("button", { class: "btn", onclick: () => api.openInEditor(a.id, ed.id).catch((e) => dialog.alert(t("edit.openFailed", { name: ed.name }), errorText(e))) }, t("edit.openIn", { name: ed.name })));
      }
      panel.append(h("h4", {}, t("edit.external")), ext);
    } else if (a.kind === "raw") {
      panel.append(h("p", { class: "hint" }, t("edit.installHint")));
    }
    this.side.replaceChildren(h("h3", {}, t("edit.title")), panel);
  }

  /** 90° rotation: the crop rotates with the photo. */
  private rotate(deg: 90 | 270) {
    // With the photo flipped the internal rotation goes the opposite way to turn
    // in the button's direction.
    this.adj.rot = (this.adj.rot + (this.adj.flip ? 360 - deg : deg)) % 360;
    const [x, y, w, hh] = this.adj.crop;
    this.adj.crop = deg === 90 ? [1 - y - hh, x, hh, w] : [y, 1 - x - w, hh, w];
    this.drawGl();
  }

  // ---------- Crop ----------

  private startCrop() {
    if (!this.gl || !this.stage.contains(this.gl.canvas)) return;
    this.cropping = true;
    this.renderSide();
    this.drawGl();
    this.showCropBox();
  }

  private endCrop() {
    if (!this.cropping) return;
    this.cropping = false;
    this.cropBox?.remove();
    this.cropBox = undefined;
    if (this.mode === "edit") this.renderSide();
    this.drawGl();
  }

  /** Requested width/height ratio, in fractions of the image. */
  private ratioInFractions(): number | null {
    if (!this.gl || !this.cropRatio) return null;
    const [ow, oh] = this.gl.orientedSize(this.adj);
    const r = this.cropRatio === "orig" ? ow / oh : this.cropRatio;
    return (r * oh) / ow;
  }

  /** Fits the crop to the chosen ratio, as large as possible and centered. */
  private applyRatio() {
    const k = this.ratioInFractions();
    if (k === null) return;
    let [x, y, w, hh] = this.adj.crop;
    const cx = x + w / 2, cy = y + hh / 2;
    if (w / hh > k) w = hh * k; else hh = w / k;
    x = Math.min(Math.max(cx - w / 2, 0), 1 - w);
    y = Math.min(Math.max(cy - hh / 2, 0), 1 - hh);
    this.adj.crop = [x, y, w, hh];
    this.placeCropBox();
  }

  private showCropBox() {
    this.cropBox?.remove();
    const box = h("div", { class: "crop-box" });
    for (const hd of ["nw", "n", "ne", "e", "se", "s", "sw", "w"]) box.append(h("div", { class: `crop-h ${hd}`, "data-h": hd }));
    box.append(h("div", { class: "crop-grid" }));
    box.addEventListener("pointerdown", (e) => this.cropDrag(e));
    this.stage.append(box);
    this.cropBox = box;
    this.placeCropBox();
  }

  private placeCropBox() {
    const box = this.cropBox, c = this.gl?.canvas;
    if (!box || !c) return;
    const r = c.getBoundingClientRect(), sr = this.stage.getBoundingClientRect();
    const [x, y, w, hh] = this.adj.crop;
    box.style.left = `${r.left - sr.left + x * r.width}px`;
    box.style.top = `${r.top - sr.top + y * r.height}px`;
    box.style.width = `${w * r.width}px`;
    box.style.height = `${hh * r.height}px`;
  }

  private cropDrag(e: PointerEvent) {
    const c = this.gl?.canvas, box = this.cropBox;
    if (!c || !box) return;
    e.preventDefault();
    const handle = (e.target as HTMLElement).dataset.h ?? "move";
    const r = c.getBoundingClientRect();
    const start = [...this.adj.crop];
    const sx = e.clientX, sy = e.clientY;
    const k = this.ratioInFractions();
    const MIN = 0.05;
    const move = (ev: PointerEvent) => {
      const dx = (ev.clientX - sx) / r.width, dy = (ev.clientY - sy) / r.height;
      let [x, y, w, hh] = start;
      if (handle === "move") {
        x = Math.min(Math.max(x + dx, 0), 1 - w);
        y = Math.min(Math.max(y + dy, 0), 1 - hh);
      } else {
        let l = x, t = y, rr = x + w, b = y + hh;
        if (handle.includes("w")) l = Math.min(Math.max(l + dx, 0), rr - MIN);
        if (handle.includes("e")) rr = Math.max(Math.min(rr + dx, 1), l + MIN);
        if (handle.includes("n")) t = Math.min(Math.max(t + dy, 0), b - MIN);
        if (handle.includes("s")) b = Math.max(Math.min(b + dy, 1), t + MIN);
        if (k !== null) {
          // Locked ratio: the dragged side leads, the other adapts
          // while staying inside the photo.
          let nw = rr - l, nh = b - t;
          if (handle === "n" || handle === "s") nw = nh * k; else nh = nw / k;
          const maxW = handle.includes("w") ? rr : 1 - l, maxH = handle.includes("n") ? b : 1 - t;
          if (nw > maxW) { nw = maxW; nh = nw / k; }
          if (nh > maxH) { nh = maxH; nw = nh * k; }
          if (handle.includes("w")) l = rr - nw; else rr = l + nw;
          if (handle.includes("n")) t = b - nh; else b = t + nh;
        }
        [x, y, w, hh] = [l, t, rr - l, b - t];
      }
      this.adj.crop = [x, y, w, hh];
      this.placeCropBox();
    };
    capturePointer(box, e, move);
  }

  // ---------- Zoom ----------

  private resetZoom() {
    this.zoom = 1; this.panX = 0; this.panY = 0;
    this.applyZoom();
  }

  private zoomTarget(): HTMLElement | null {
    const el = this.stage.querySelector<HTMLElement>(":scope > img, :scope > canvas");
    return el && !this.cropping ? el : null;
  }

  private applyZoom() {
    const el = this.stage.querySelector<HTMLElement>(":scope > img, :scope > canvas");
    if (!el) return;
    el.style.transform = this.zoom === 1 ? "" : `translate(${this.panX}px, ${this.panY}px) scale(${this.zoom})`;
    this.stage.classList.toggle("zoomed", this.zoom > 1);
  }

  /** Magnification at which one photo pixel is one screen pixel. */
  private actualSize(el: HTMLElement): number {
    const natural = el instanceof HTMLImageElement ? el.naturalWidth : (el as HTMLCanvasElement).width;
    const shown = el.getBoundingClientRect().width / this.zoom;
    return Math.max(1, (natural / devicePixelRatio) / shown);
  }

  /** Zoom around the screen point (cx, cy). */
  private zoomAt(next: number, cx: number, cy: number) {
    const el = this.zoomTarget();
    if (!el) return;
    const max = Math.max(4, this.actualSize(el) * 2);
    next = Math.min(Math.max(next, 1), max);
    const sr = this.stage.getBoundingClientRect();
    const ox = cx - (sr.left + sr.width / 2), oy = cy - (sr.top + sr.height / 2);
    const k = next / this.zoom;
    this.panX = ox - (ox - this.panX) * k;
    this.panY = oy - (oy - this.panY) * k;
    this.zoom = next;
    if (next === 1) { this.panX = 0; this.panY = 0; }
    this.clampPan(el);
    this.applyZoom();
  }

  /** The photo does not move away from the edges more than needed. */
  private clampPan(el: HTMLElement) {
    const r = el.getBoundingClientRect(), sr = this.stage.getBoundingClientRect();
    const w = (r.width / (this.zoom || 1)) * this.zoom, hh = r.height;
    const mx = Math.max(0, (w - sr.width) / 2), my = Math.max(0, (hh - sr.height) / 2);
    this.panX = Math.min(Math.max(this.panX, -mx), mx);
    this.panY = Math.min(Math.max(this.panY, -my), my);
  }

  private setupZoom() {
    this.stage.addEventListener("wheel", (e) => {
      if (!this.zoomTarget()) return;
      // Pinch and scroll arrive dozens of times per second: no transition,
      // otherwise the image lags behind the finger.
      if (e.ctrlKey || e.metaKey || this.zoom > 1) {
        this.stage.classList.add("panning");
        clearTimeout(this.wheelTimer);
        this.wheelTimer = window.setTimeout(() => this.stage.classList.remove("panning"), 150);
      }
      // Trackpad pinch (arrives as ctrl+wheel) or wheel with ctrl/cmd.
      if (e.ctrlKey || e.metaKey) {
        e.preventDefault();
        this.zoomAt(this.zoom * Math.exp(-e.deltaY * 0.01), e.clientX, e.clientY);
      } else if (this.zoom > 1) {
        // Zoomed in: two fingers / wheel move the photo.
        e.preventDefault();
        this.panX -= e.deltaX; this.panY -= e.deltaY;
        this.clampPan(this.zoomTarget()!);
        this.applyZoom();
      }
    }, { passive: false });
    this.stage.addEventListener("dblclick", (e) => {
      const el = this.zoomTarget();
      if (!el) return;
      this.zoomAt(this.zoom > 1 ? 1 : Math.max(2, this.actualSize(el)), e.clientX, e.clientY);
    });
    this.stage.addEventListener("pointerdown", (e) => {
      if (this.zoom <= 1 || !this.zoomTarget() || e.button !== 0) return;
      const sx = e.clientX - this.panX, sy = e.clientY - this.panY;
      this.stage.classList.add("panning");
      capturePointer(this.stage, e, (ev) => {
        const el = this.zoomTarget();
        if (!el) return;
        this.panX = ev.clientX - sx; this.panY = ev.clientY - sy;
        this.clampPan(el);
        this.applyZoom();
      }, () => this.stage.classList.remove("panning"));
    });
  }

  /**
   * Magic wand: computes light and color from the photo and puts them in the
   * sliders; a second click restores the previous values. It is saved like any
   * other edit, when leaving the editor.
   */
  private async toggleAuto() {
    const a = this.cur;
    if (!a || a.kind === "video" || this.autoBusy.has(a.id)) return;
    if (this.autoPrev) {
      Object.assign(this.adj, this.autoPrev);
      this.autoPrev = null;
      this.renderAutoSide();
      this.announce(t("edit.autoUndone"));
      return;
    }
    this.autoBusy.add(a.id);
    this.renderAutoSide();
    this.announce(t("edit.autoWorking"));
    // Measure only the part that remains with the current geometry (even if
    // not saved yet).
    const { rot, flip, angle, crop } = this.adj;
    let v: Awaited<ReturnType<typeof api.autoAdjust>>;
    try {
      v = await api.autoAdjust(a.id, JSON.stringify({ rot, flip, angle, crop }));
    } catch (e) {
      this.autoBusy.delete(a.id);
      this.announce("");
      if (this.cur !== a) return;
      this.renderAutoSide();
      await dialog.alert(t("edit.autoFailed"), errorText(e));
      this.side.querySelector<HTMLElement>(".auto-btn")?.focus();
      return;
    }
    this.autoBusy.delete(a.id);
    // Meanwhile the user moved to another photo or left the editor.
    if (this.cur !== a || this.mode !== "edit") { this.announce(""); return; }
    const prev = {} as Record<(typeof AUTO_KEYS)[number], number>;
    for (const k of AUTO_KEYS) { prev[k] = this.adj[k]; this.adj[k] = v[k]; }
    this.autoPrev = prev;
    this.renderAutoSide();
    this.announce(t("edit.autoApplied"));
  }

  /**
   * Text for screen readers in the persistent live region. The region is
   * emptied first, so the same text repeated is announced again; a later
   * call cancels a text still waiting to be shown.
   */
  private announce(text: string) {
    cancelAnimationFrame(this.announceFrame);
    this.status.textContent = "";
    if (text) this.announceFrame = requestAnimationFrame(() => { this.status.textContent = text; });
  }

  /** Redraws panel and photo after the wand. Focus goes back to the same
   *  control of the rebuilt panel (the wand, or the slider in use meanwhile);
   *  if it was lost, to the wand. */
  private renderAutoSide() {
    const act = document.activeElement;
    const controls = () => [...this.side.querySelectorAll<HTMLElement>("button, input, select, textarea")];
    const at = act instanceof HTMLElement && this.side.contains(act) ? controls().indexOf(act) : -1;
    const lost = !act || act === document.body;
    this.renderSide();
    if (at >= 0) controls()[at]?.focus();
    else if (lost) this.side.querySelector<HTMLElement>(".auto-btn")?.focus();
    this.drawGl();
  }

  /** Saves the adjustments of the current photo; false (with an alert) if it fails. */
  private async saveEdit(): Promise<boolean> {
    const a = this.cur;
    if (!a || a.kind === "video") return true;
    const json = isIdentity(this.adj) ? null : JSON.stringify(this.adj);
    if (json === a.adjustments) return true;
    try {
      await api.setAdjustments(a.id, json);
    } catch (e) {
      await dialog.alert(t("edit.saveFailed"), errorText(e));
      return false;
    }
    a.adjustments = json;
    this.mark(a.id, "edit");
    return true;
  }

  private async editLocation() {
    const a = this.cur!;
    const { pickLocation } = await import("./map");
    const r = await pickLocation(a.lat, a.lon);
    if (r === null) return;
    const [lat, lon] = r === "remove" ? [null, null] : r;
    try { await api.setLocation([a.id], lat, lon); } catch (e) { void dialog.alert(t("info.locationFailed"), errorText(e)); return; }
    a.lat = lat; a.lon = lon;
    this.mark(a.id, "other");
    this.renderSide();
  }

  private async editDate() {
    const a = this.cur!;
    const ts = await askDate(a.taken_at);
    if (ts === null) return;
    try { await api.setTakenAt([a.id], ts); } catch (e) { void dialog.alert(t("date.saveFailed"), errorText(e)); return; }
    a.taken_at = ts;
    this.mark(a.id, "date");
    if (this.cur !== a) return;
    this.title.querySelector(".v-date")!.textContent = fmtFull(ts);
    this.renderSide();
  }

  private paintFav(on: boolean) {
    this.favBtn.replaceChildren(icon(on ? "heartFill" : "heart"));
    this.favBtn.classList.toggle("on", on);
    this.favBtn.setAttribute("aria-pressed", String(on));
  }

  private async toggleFav() {
    const a = this.cur;
    if (!a) return;
    const paint = () => {
      if (this.cur?.id !== a.id) return; // meanwhile the user moved to another photo
      this.paintFav(a.favorite);
    };
    a.favorite = !a.favorite;
    paint();
    try {
      await api.setFavorite([a.id], a.favorite);
      this.mark(a.id, "fav");
    } catch (e) {
      a.favorite = !a.favorite;
      paint();
      void dialog.alert(t("v.favFailed"), errorText(e));
    }
  }

  /**
   * Shares the shown photo: RAW and edited photos go out as JPEG with
   * development and edits applied, the others as the original. On macOS the
   * system share sheet opens under the button; elsewhere the file is
   * shown in the file manager.
   */
  private async share() {
    const a = this.cur;
    if (!a || this.sharing) return;
    this.sharing = true;
    this.shareBtn.setAttribute("aria-busy", "true");
    try {
      const r = this.shareBtn.getBoundingClientRect();
      await api.shareAsset(a.id, { x: r.left, y: r.top, w: r.width, h: r.height });
    } catch (e) {
      void dialog.alert(t("common.opFailed"), errorText(e));
    } finally {
      this.sharing = false;
      this.shareBtn.removeAttribute("aria-busy");
    }
  }

  private async trash() {
    // Only the shown and loaded photo (`cur` is cleared when changing photo).
    const a = this.cur;
    if (!a || this.inTrash || this.trashing) return;
    this.trashing = true;
    try { await api.trash([a.id]); } catch (e) { void dialog.alert(t("v.deleteFailed"), errorText(e)); return; } finally { this.trashing = false; }
    this.mark(a.id, "trash");
    this.invalidate(a.id);
    // Meanwhile the user may have moved on: remove by id.
    const i = this.ids.indexOf(a.id);
    if (i < 0) return;
    this.ids.splice(i, 1);
    if (!this.ids.length) { this.cur = undefined; return void this.close(); }
    if (i < this.index) this.index--;
    this.index = Math.min(this.index, this.ids.length - 1);
    if (this.cur === a) { this.cur = undefined; void this.load(); }
    else if (this.cur) this.setTitle(this.cur.taken_at, this.cur.filename);
  }

  private onKey(e: KeyboardEvent) {
    if (!this.isOpen) return;
    const target = e.target as HTMLElement;
    // Text fields and dialogs handle their own keys; the Live button handles
    // Enter and Space (playback while held down); running jobs and
    // warnings (outside the viewer) handle theirs.
    if (target.closest?.("input:not([type=range]),textarea,select,[contenteditable],.dlg-back,.panels,.warnings") || dialog.isOpen()) return;
    if (target.closest?.(".live-badge") && (e.key === "Enter" || e.key === " ")) return;
    e.stopPropagation();
    if (e.metaKey || e.ctrlKey || e.altKey) return;
    const onRange = target.matches?.("input[type=range]") ?? false;
    // Letters also with non-Latin keyboards (keyCode); zoom symbols by character.
    const zoomBy = (k: number) => { const r = this.stage.getBoundingClientRect(); this.zoomAt(this.zoom * k, r.left + r.width / 2, r.top + r.height / 2); };
    switch (e.key === "+" || e.key === "=" ? "Equal" : e.key === "-" ? "Minus" : keyCode(e)) {
      case "Escape": if (this.cropping) this.endCrop(); else if (this.zoom > 1) this.resetZoom(); else void this.close(); break;
      case "Equal": case "NumpadAdd": zoomBy(1.5); break;
      case "Minus": case "NumpadSubtract": zoomBy(1 / 1.5); break;
      case "Digit0": case "Numpad0": this.resetZoom(); break;
      // On sliders the arrows change the value, not the photo.
      case "ArrowLeft": if (onRange) return; if (this.zoom === 1) void this.go(-1, e.repeat); break;
      case "ArrowRight": if (onRange) return; if (this.zoom === 1) void this.go(1, e.repeat); break;
      case "KeyF": void this.toggleFav(); break;
      case "KeyI": this.setMode(this.mode === "info" ? "none" : "info"); break;
      case "KeyE": this.toggleEdit(); break;
      case "Backspace": case "Delete": void this.trash(); break;
      default: return;
    }
    e.preventDefault();
  }
}

/**
 * Alt text of the photo: title or caption written by the user,
 * otherwise date and place (the file name does not describe the photo).
 */
function altText(d: AssetDetail): string {
  const own = d.title?.trim() || d.caption?.trim();
  if (own) return own;
  const place = d.lat != null && d.lon != null ? fmtCoords(d.lat, d.lon) : "";
  return [fmtFull(d.taken_at), place].filter(Boolean).join(" · ");
}

/**
 * Drag with the pointer captured by `el`: `move` on every movement,
 * `end` on release (or if the system cancels the gesture).
 */
function capturePointer(el: HTMLElement, down: PointerEvent, move: (e: PointerEvent) => void, end?: () => void) {
  el.setPointerCapture(down.pointerId);
  const up = () => {
    el.removeEventListener("pointermove", move);
    el.removeEventListener("pointerup", up);
    el.removeEventListener("pointercancel", up);
    end?.();
  };
  el.addEventListener("pointermove", move);
  el.addEventListener("pointerup", up);
  el.addEventListener("pointercancel", up);
}

/** Stops a video and frees its connection (removing the element is not enough). */
function stopVideo(v: HTMLVideoElement) {
  v.pause();
  v.removeAttribute("src");
  v.load();
}
