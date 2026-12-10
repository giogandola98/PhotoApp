// Visualizzatore a schermo intero: foto/video/Live Photo, pannello info,
// editing di base (WebGL) e apertura in editor RAW esterni.
import { api, media, h, fmtFull, fmtDuration, formatBytes, fmtShot, fmtInputDate, parseInputDate, type AssetDetail, type Editor } from "./api";
import { icon } from "./icons";
import { dialog } from "./dialog";
import { GlRenderer, DEFAULT_ADJ, FULL_CROP, SLIDERS, parseAdj, isIdentity, cloneAdj, type Adjustments } from "./editor";

/** Proporzioni proposte per il ritaglio (larghezza/altezza; 0 = libero). */
const RATIOS: [string, number | "orig"][] = [["Libero", 0], ["Originale", "orig"], ["Quadrato", 1], ["4:3", 4 / 3], ["3:2", 3 / 2], ["16:9", 16 / 9], ["3:4", 3 / 4], ["9:16", 9 / 16]];

export class Viewer {
  readonly el: HTMLDivElement;
  private stage: HTMLDivElement;
  private title: HTMLDivElement;
  private side: HTMLDivElement;
  private favBtn: HTMLButtonElement;
  private ids: number[] = [];
  private index = 0;
  private cur?: AssetDetail;
  private mode: "none" | "info" | "edit" = "none";
  private gl?: GlRenderer;
  private adj: Adjustments = cloneAdj(DEFAULT_ADJ);
  /** Sotto-modalità ritaglio: si vede tutta la foto con il riquadro sopra. */
  private cropping = false;
  private cropRatio: number | "orig" = 0;
  private cropBox?: HTMLDivElement;
  // Zoom del visualizzatore (fuori dalla modifica).
  private zoom = 1;
  private panX = 0;
  private panY = 0;
  private editors: Editor[] = [];
  private loadToken = 0;
  onClose: (changed: boolean) => void = () => {};
  onShowOnMap: (lat: number, lon: number) => void = () => {};
  private changed = false;

  constructor() {
    this.title = h("div", { class: "v-title" });
    this.favBtn = h("button", { class: "icon-btn", title: "Preferito (F)", onclick: () => this.toggleFav() }, icon("heart"));
    const top = h("div", { class: "v-top", "data-tauri-drag-region": "" },
      h("button", { class: "icon-btn back", title: "Indietro (Esc)", onclick: () => this.close() }, icon("back"), "Libreria"),
      this.title,
      h("div", { class: "v-actions" },
        this.favBtn,
        h("button", { class: "icon-btn", title: "Info (I)", onclick: () => this.setMode(this.mode === "info" ? "none" : "info") }, icon("info")),
        h("button", { class: "btn", title: "Modifica (E)", onclick: () => this.setMode(this.mode === "edit" ? "none" : "edit") }, "Modifica"),
        h("button", { class: "icon-btn", title: "Elimina", onclick: () => this.trash() }, icon("trash")),
      ),
    );
    this.stage = h("div", { class: "v-stage" });
    this.side = h("div", { class: "v-side" });
    const prev = h("button", { class: "v-nav left", onclick: () => this.go(-1) }, icon("back", 26));
    const next = h("button", { class: "v-nav right", onclick: () => this.go(1) }, icon("back", 26));
    this.el = h("div", { class: "viewer hidden" }, top, h("div", { class: "v-body" }, h("div", { class: "v-main" }, this.stage, prev, next), this.side));
    // Fase di cattura: quando il visualizzatore è aperto, i tasti non
    // arrivano alla griglia sottostante.
    window.addEventListener("keydown", (e) => this.onKey(e), true);
    window.addEventListener("resize", () => this.placeCropBox());
    this.setupZoom();
    api.externalEditors().then((e) => (this.editors = e)).catch(() => {});
  }

  get isOpen() { return !this.el.classList.contains("hidden"); }

  open(ids: number[], index: number) {
    this.ids = ids;
    this.index = index;
    this.changed = false;
    this.el.classList.remove("hidden");
    this.load();
  }

  close() {
    if (this.mode === "edit") this.saveEdit();
    this.loadToken++; // annulla i caricamenti in corso
    this.el.classList.add("hidden");
    this.stage.replaceChildren();
    this.gl?.release();
    this.setMode("none");
    this.onClose(this.changed);
  }

  private go(d: number) {
    const n = this.index + d;
    if (n < 0 || n >= this.ids.length) return;
    if (this.mode === "edit") this.saveEdit();
    this.index = n;
    this.load();
  }

  private async load() {
    const token = ++this.loadToken;
    try {
      await this.loadInner(token);
    } catch (e) {
      if (token === this.loadToken) this.stage.replaceChildren(h("div", { class: "v-error" }, `Impossibile aprire questo elemento: ${e}`));
    }
  }

  private async loadInner(token: number) {
    const a = await api.asset(this.ids[this.index]);
    if (token !== this.loadToken) return;
    this.cur = a;
    this.adj = parseAdj(a.adjustments) ?? cloneAdj(DEFAULT_ADJ);
    this.cropping = false;
    this.resetZoom();
    this.title.replaceChildren(
      h("div", { class: "v-date" }, fmtFull(a.taken_at)),
      h("div", { class: "v-sub" }, `${this.index + 1} di ${this.ids.length} · ${a.filename}`),
    );
    this.favBtn.replaceChildren(icon(a.favorite ? "heartFill" : "heart"));
    this.favBtn.classList.toggle("on", a.favorite);
    this.stage.replaceChildren(h("div", { class: "spinner" }));

    if (a.kind === "video") {
      const v = h("video", { src: media.video(a.id), controls: true, autoplay: true, playsInline: true });
      this.stage.replaceChildren(v);
    } else {
      const img = h("img", { crossOrigin: "anonymous", draggable: "false" });
      img.src = media.view(a.id, a.edited_hash ?? "");
      try { await img.decode(); } catch { /* gestito da onerror sotto */ }
      if (token !== this.loadToken) return;
      if (!img.naturalWidth) {
        this.stage.replaceChildren(h("div", { class: "v-error" }, "Impossibile mostrare questa foto (formato non decodificabile su questo sistema)."));
      } else if ((!isIdentity(this.adj) || this.mode === "edit") && this.ensureGl()) {
        this.gl!.setImage(img);
        this.drawGl();
        this.stage.replaceChildren(this.gl!.canvas);
        if (this.cropping) this.showCropBox();
      } else {
        this.stage.replaceChildren(img);
      }
      if (a.live_video_id) this.addLive(a.live_video_id);
      // Precarica le foto vicine.
      for (const d of [1, -1]) {
        const id = this.ids[this.index + d];
        // Stesso URL che userà la vista (con la versione modificata), così il
        // precaricamento non va sprecato.
        if (id) api.asset(id).then((n) => { new Image().src = media.view(id, n.edited_hash ?? ""); }).catch(() => {});
      }
    }
    this.renderSide();
  }

  private addLive(videoId: number) {
    const badge = h("button", { class: "live-badge", title: "Tieni premuto per riprodurre" }, icon("live", 14), "LIVE");
    let video: HTMLVideoElement | null = null;
    const play = () => {
      video = h("video", { src: media.video(videoId), autoplay: true, muted: false, playsInline: true, class: "live-video" });
      video.addEventListener("ended", stop);
      this.stage.append(video);
    };
    const stop = () => { video?.remove(); video = null; };
    badge.addEventListener("mousedown", play);
    badge.addEventListener("mouseup", stop);
    badge.addEventListener("mouseleave", stop);
    this.stage.append(badge);
  }

  /** Renderer WebGL, o `null` se il sistema non supporta WebGL2. */
  private ensureGl(): GlRenderer | null {
    if (!this.gl) {
      try { this.gl = new GlRenderer(); } catch { return null; }
    }
    return this.gl;
  }

  /** Ridisegna al massimo una volta per fotogramma (cursori trascinati). */
  private renderRaf = 0;
  private redraw() {
    if (this.renderRaf) return;
    this.renderRaf = requestAnimationFrame(() => { this.renderRaf = 0; this.drawGl(); });
  }

  /** Disegna con le regolazioni; durante il ritaglio mostra tutta la foto. */
  private drawGl() {
    this.gl?.render(this.adj, this.cropping ? null : this.adj.crop);
    if (this.cropping) requestAnimationFrame(() => this.placeCropBox());
  }

  private setMode(m: "none" | "info" | "edit") {
    if (this.mode === "edit" && m !== "edit") { this.endCrop(); this.saveEdit(); }
    this.resetZoom();
    this.mode = m;
    this.el.classList.toggle("with-side", m !== "none");
    if (m === "edit" && this.cur && this.cur.kind !== "video") this.load();
    else this.renderSide();
  }

  /** Volti riconosciuti nella foto: clic per dare o correggere il nome. */
  private async renderFaces(id: number, box: HTMLElement) {
    const faces = await api.assetFaces(id).catch(() => []);
    if (!faces.length || this.cur?.id !== id) return;
    const chips = faces.map((f) => {
      const name = f.name ?? "Chi è?";
      const chip = h("button", { class: `face-chip${f.name ? "" : " unknown"}`, title: f.name ? "Cambia nome" : "Dai un nome" },
        h("img", { src: media.face(f.id), alt: "" }), h("span", {}, name));
      chip.addEventListener("click", async () => {
        const v = await dialog.prompt(f.name ? "Chi è questa persona?" : "Chi è?", f.name ?? "", { placeholder: "Nome", ok: "Salva",
          message: f.name ? "Scrivi un altro nome per spostare il volto, oppure svuota il campo se non è questa persona." : "Le altre foto della stessa persona riceveranno lo stesso nome." });
        if (v === null) return;
        try {
          const n = v.trim();
          if (!n) await api.setFacePerson(f.id, null);
          else if (f.person_id !== null && !f.name) await api.namePerson(f.person_id, n);
          else await api.setFacePerson(f.id, null, n);
          this.changed = true;
        } catch (e) { dialog.alert("Operazione non riuscita", String(e)); }
        this.renderFaces(id, box);
      });
      return chip;
    });
    box.replaceChildren(h("h4", {}, "Persone"), h("div", { class: "face-chips" }, ...chips));
  }

  private renderSide() {
    const a = this.cur;
    if (!a || this.mode === "none") { this.side.replaceChildren(); return; }
    if (this.mode === "info") {
      const saved = a.orig_size > 0 ? Math.round(100 * (1 - a.stored_size / a.orig_size)) : 0;
      // Titolo e didascalia: si salvano uscendo dal campo.
      const title = h("input", { class: "side-title", value: a.title ?? "", placeholder: "Aggiungi un titolo", spellcheck: false });
      const caption = h("textarea", { class: "side-caption", placeholder: "Aggiungi una didascalia", rows: 2 }, a.caption ?? "");
      const saveText = async () => {
        const t = title.value.trim() || null, c = caption.value.trim() || null;
        if (t === (a.title ?? null) && c === (a.caption ?? null)) return;
        try { await api.setText(a.id, t, c); a.title = t; a.caption = c; this.changed = true; }
        catch (e) { dialog.alert("Impossibile salvare", String(e)); }
      };
      title.addEventListener("change", saveText);
      caption.addEventListener("change", saveText);
      title.addEventListener("keydown", (e) => { if (e.key === "Enter") title.blur(); });

      const shot = h("dd", {}, fmtShot(a.shot) ?? "…");
      const rows: [string, string | Node | null][] = [
        ["File", a.filename],
        ["Data", h("span", {}, fmtFull(a.taken_at), " ", h("button", { class: "link", onclick: () => this.editDate() }, "Modifica"))],
        ["Fotocamera", [a.make, a.model].filter(Boolean).join(" ") || null],
        ["Obiettivo", a.lens],
        ["Scatto", a.kind === "video" ? null : shot],
        ["Dimensioni", a.width && a.height ? `${a.width} × ${a.height} (${((a.width * a.height) / 1e6).toFixed(1)} MP)` : null],
        ["Durata", a.duration_ms ? fmtDuration(a.duration_ms) : null],
        ["Originale", formatBytes(a.orig_size)],
        ["Su disco", `${formatBytes(a.stored_size)}${saved > 0 ? ` (−${saved}%, ${a.codec})` : ""}`],
        ["Versione", a.edited_hash ? "Modificata in Apple Foto" : a.has_apple_edit ? "Originale (esiste una versione modificata)" : null],
        ["Tipo", a.screenshot ? "Screenshot" : null],
        ["Posizione", a.lat != null && a.lon != null ? `${a.lat.toFixed(5)}, ${a.lon.toFixed(5)}` : "Nessuna"],
      ];
      const list = h("dl", { class: "info" });
      for (const [k, v] of rows) {
        if (!v) continue;
        list.append(h("dt", {}, k), v instanceof HTMLElement && v.tagName === "DD" ? v : h("dd", {}, v));
      }
      // Dati di scatto: per le foto importate prima della 0.1.2 si leggono ora dal file.
      if (a.kind !== "video") {
        if (a.exif_read) { if (!fmtShot(a.shot)) shot.previousElementSibling?.remove(), shot.remove(); }
        else api.shotInfo(a.id).then((si) => {
          a.shot = si; a.exif_read = true;
          const t = fmtShot(si);
          if (t) shot.textContent = t; else { shot.previousElementSibling?.remove(); shot.remove(); }
        }).catch(() => { shot.previousElementSibling?.remove(); shot.remove(); });
      }
      const geo = h("div", { class: "side-actions" });
      if (a.lat != null && a.lon != null) {
        geo.append(h("button", { class: "btn", onclick: () => { this.close(); this.onShowOnMap(a.lat!, a.lon!); } }, "Mostra sulla mappa"));
      }
      geo.append(h("button", { class: "btn", onclick: () => this.editLocation() }, a.lat != null ? "Modifica posizione" : "Aggiungi posizione"));
      if (a.has_apple_edit) {
        // Versione modificata in Apple Foto: si può tornare all'originale (e viceversa).
        const showingEdit = a.edited_hash !== null;
        geo.append(h("button", { class: "btn", onclick: async () => {
          try { await api.setUseOriginal(a.id, showingEdit); } catch (e) { dialog.alert("Operazione non riuscita", String(e)); return; }
          this.changed = true;
          this.load();
        } }, showingEdit ? "Mostra l'originale" : "Mostra la versione di Apple Foto"));
      }
      const people = h("div", { class: "side-people" });
      if (a.kind !== "video") this.renderFaces(a.id, people);
      this.side.replaceChildren(h("h3", {}, "Informazioni"), title, caption, list, people, geo);
      return;
    }
    // Modalità modifica.
    const panel = h("div", { class: "edit" });
    let group = "";
    for (const s of SLIDERS) {
      if (s.group !== group) { group = s.group; panel.append(h("h4", {}, group)); }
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
      panel.append(h("label", { class: "slider" }, h("span", {}, s.label), val, input));
    }
    // Ritaglio e raddrizzamento.
    const angleVal = h("span", { class: "val" }, `${this.adj.angle.toFixed(1)}°`);
    const angle = h("input", { type: "range", min: "-45", max: "45", step: "0.1", value: String(this.adj.angle) });
    angle.addEventListener("input", () => { this.adj.angle = parseFloat(angle.value); angleVal.textContent = `${this.adj.angle.toFixed(1)}°`; this.redraw(); });
    angle.addEventListener("dblclick", () => { this.adj.angle = 0; angle.value = "0"; angleVal.textContent = "0.0°"; this.redraw(); });
    const ratios = h("div", { class: "ratio-row" });
    for (const [label, r] of RATIOS) {
      ratios.append(h("button", { class: `chip${this.cropRatio === r ? " on" : ""}`, onclick: () => { this.cropRatio = r; this.applyRatio(); this.renderSide(); } }, label));
    }
    panel.append(
      h("h4", {}, "Ritaglio"),
      h("div", { class: "side-actions" },
        h("button", { class: `btn${this.cropping ? " primary" : ""}`, onclick: () => (this.cropping ? this.endCrop() : this.startCrop()) }, this.cropping ? "Fine ritaglio" : "Ritaglia e raddrizza"),
        h("button", { class: "btn", onclick: () => { this.adj.crop = [...FULL_CROP]; this.adj.angle = 0; this.renderSide(); this.drawGl(); } }, "Annulla ritaglio")),
      ...(this.cropping ? [ratios, h("label", { class: "slider" }, h("span", {}, "Raddrizza"), angleVal, angle)] : []),
    );
    panel.append(
      h("h4", {}, "Geometria"),
      h("div", { class: "side-actions" },
        h("button", { class: "btn", onclick: () => this.rotate(270) }, icon("rotL", 15), "Ruota"),
        h("button", { class: "btn", onclick: () => this.rotate(90) }, icon("rotR", 15), "Ruota"),
        h("button", { class: "btn", onclick: () => { this.adj.flip = !this.adj.flip; const [x, y, w, hh] = this.adj.crop; this.adj.crop = [1 - x - w, y, w, hh]; this.adj.angle = -this.adj.angle; this.drawGl(); } }, icon("flip", 15), "Rifletti"),
      ),
      h("div", { class: "side-actions" },
        h("button", { class: "btn", onclick: () => { this.adj = cloneAdj(DEFAULT_ADJ); this.renderSide(); this.drawGl(); } }, "Ripristina originale"),
        h("button", { class: "btn primary", onclick: () => this.setMode("none") }, "Fine"),
      ),
    );
    if (a.kind === "raw") {
      panel.append(h("p", { class: "hint" }, "Le regolazioni lavorano sull'anteprima del RAW. Per lo sviluppo completo usa un editor dedicato:"));
    }
    if (this.editors.length) {
      const ext = h("div", { class: "side-actions" });
      for (const ed of this.editors) {
        ext.append(h("button", { class: "btn", onclick: () => api.openInEditor(a.id, ed.id).catch((e) => dialog.alert(`Impossibile aprire ${ed.name}`, String(e))) }, `Apri in ${ed.name}`));
      }
      panel.append(h("h4", {}, "Editor esterni"), ext);
    } else if (a.kind === "raw") {
      panel.append(h("p", { class: "hint" }, "Installa darktable o RawTherapee (gratuiti) per averli qui."));
    }
    this.side.replaceChildren(h("h3", {}, "Modifica"), panel);
  }

  /** Rotazione di 90°: il ritaglio ruota con la foto. */
  private rotate(deg: 90 | 270) {
    // Con la foto riflessa la rotazione interna va al contrario per girare
    // nel verso del pulsante.
    this.adj.rot = (this.adj.rot + (this.adj.flip ? 360 - deg : deg)) % 360;
    const [x, y, w, hh] = this.adj.crop;
    this.adj.crop = deg === 90 ? [1 - y - hh, x, hh, w] : [y, 1 - x - w, hh, w];
    this.drawGl();
  }

  // ---------- Ritaglio ----------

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

  /** Rapporto larghezza/altezza richiesto, in frazioni dell'immagine. */
  private ratioInFractions(): number | null {
    if (!this.gl || !this.cropRatio) return null;
    const [ow, oh] = this.gl.orientedSize(this.adj);
    const r = this.cropRatio === "orig" ? ow / oh : this.cropRatio;
    return (r * oh) / ow;
  }

  /** Adatta il ritaglio alle proporzioni scelte, il più grande possibile e centrato. */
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
    box.setPointerCapture(e.pointerId);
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
          // Proporzioni bloccate: comanda il lato trascinato, l'altro si adegua
          // restando dentro la foto.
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
    const up = () => { box.removeEventListener("pointermove", move); box.removeEventListener("pointerup", up); box.removeEventListener("pointercancel", up); };
    box.addEventListener("pointermove", move);
    box.addEventListener("pointerup", up);
    box.addEventListener("pointercancel", up);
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

  /** Ingrandimento in cui un pixel della foto è un pixel dello schermo. */
  private actualSize(el: HTMLElement): number {
    const natural = el instanceof HTMLImageElement ? el.naturalWidth : (el as HTMLCanvasElement).width;
    const shown = el.getBoundingClientRect().width / this.zoom;
    return Math.max(1, (natural / devicePixelRatio) / shown);
  }

  /** Zoom attorno al punto (cx, cy) dello schermo. */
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

  /** La foto non si allontana dai bordi oltre il necessario. */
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
      // Pinch sul trackpad (arriva come ctrl+rotella) o rotella con ctrl/cmd.
      if (e.ctrlKey || e.metaKey) {
        e.preventDefault();
        this.zoomAt(this.zoom * Math.exp(-e.deltaY * 0.01), e.clientX, e.clientY);
      } else if (this.zoom > 1) {
        // Ingrandita: due dita / rotella spostano la foto.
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
      this.stage.setPointerCapture(e.pointerId);
      this.stage.classList.add("panning");
      const move = (ev: PointerEvent) => {
        this.panX = ev.clientX - sx; this.panY = ev.clientY - sy;
        this.clampPan(this.zoomTarget()!);
        this.applyZoom();
      };
      const up = () => {
        this.stage.classList.remove("panning");
        this.stage.removeEventListener("pointermove", move);
        this.stage.removeEventListener("pointerup", up);
      };
      this.stage.addEventListener("pointermove", move);
      this.stage.addEventListener("pointerup", up);
    });
  }

  private async saveEdit() {
    const a = this.cur;
    if (!a || a.kind === "video") return;
    const json = isIdentity(this.adj) ? null : JSON.stringify(this.adj);
    if (json === a.adjustments) return;
    a.adjustments = json;
    this.changed = true;
    await api.setAdjustments(a.id, json);
  }

  private async editLocation() {
    const a = this.cur!;
    const { pickLocation } = await import("./map");
    const r = await pickLocation(a.lat, a.lon);
    if (r === null) return;
    const [lat, lon] = r === "remove" ? [null, null] : r;
    try { await api.setLocation([a.id], lat, lon); } catch (e) { dialog.alert("Impossibile salvare la posizione", String(e)); return; }
    a.lat = lat; a.lon = lon;
    this.changed = true;
    this.renderSide();
  }

  private async editDate() {
    const a = this.cur!;
    const v = await dialog.prompt("Data e ora dello scatto", fmtInputDate(a.taken_at), { message: "Formato: AAAA-MM-GG HH:MM (ora locale dello scatto).", ok: "Salva" });
    if (v === null) return;
    const t = parseInputDate(v);
    if (t === null) { dialog.alert("Data non valida", "Usa il formato AAAA-MM-GG HH:MM, ad esempio 2023-08-14 18:30."); return; }
    try { await api.setTakenAt([a.id], t); } catch (e) { dialog.alert("Impossibile salvare la data", String(e)); return; }
    a.taken_at = t;
    this.changed = true;
    this.title.querySelector(".v-date")!.textContent = fmtFull(t);
    this.renderSide();
  }

  private async toggleFav() {
    const a = this.cur;
    if (!a) return;
    const paint = () => {
      if (this.cur?.id !== a.id) return; // nel frattempo si è passati a un'altra foto
      this.favBtn.replaceChildren(icon(a.favorite ? "heartFill" : "heart"));
      this.favBtn.classList.toggle("on", a.favorite);
    };
    a.favorite = !a.favorite;
    paint();
    try {
      await api.setFavorite([a.id], a.favorite);
      this.changed = true;
    } catch (e) {
      a.favorite = !a.favorite;
      paint();
      dialog.alert("Impossibile aggiornare il preferito", String(e));
    }
  }

  private async trash() {
    const a = this.cur;
    if (!a) return;
    try { await api.trash([a.id]); } catch (e) { dialog.alert("Impossibile eliminare", String(e)); return; }
    this.changed = true;
    this.ids.splice(this.index, 1);
    if (!this.ids.length) return this.close();
    this.index = Math.min(this.index, this.ids.length - 1);
    this.load();
  }

  private onKey(e: KeyboardEvent) {
    if (!this.isOpen) return;
    const t = e.target as HTMLElement;
    // Campi di testo e dialoghi gestiscono i propri tasti.
    if (t.closest?.("input:not([type=range]),textarea,select,[contenteditable],.dlg-back") || document.querySelector(".dlg-back")) return;
    e.stopPropagation();
    if (e.metaKey || e.ctrlKey || e.altKey) return;
    switch (e.key) {
      case "Escape": if (this.cropping) this.endCrop(); else if (this.zoom > 1) this.resetZoom(); else this.close(); break;
      case "+": case "=": { const r = this.stage.getBoundingClientRect(); this.zoomAt(this.zoom * 1.5, r.left + r.width / 2, r.top + r.height / 2); break; }
      case "-": { const r = this.stage.getBoundingClientRect(); this.zoomAt(this.zoom / 1.5, r.left + r.width / 2, r.top + r.height / 2); break; }
      case "0": this.resetZoom(); break;
      case "ArrowLeft": if (this.zoom === 1) this.go(-1); break;
      case "ArrowRight": if (this.zoom === 1) this.go(1); break;
      case "f": case "F": this.toggleFav(); break;
      case "i": case "I": this.setMode(this.mode === "info" ? "none" : "info"); break;
      case "e": case "E": this.setMode(this.mode === "edit" ? "none" : "edit"); break;
      case "Backspace": case "Delete": this.trash(); break;
      default: return;
    }
    e.preventDefault();
  }
}
