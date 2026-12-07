// Visualizzatore a schermo intero: foto/video/Live Photo, pannello info,
// editing di base (WebGL) e apertura in editor RAW esterni.
import { api, media, h, fmtFull, fmtDuration, formatBytes, type AssetDetail, type Editor } from "./api";
import { icon } from "./icons";
import { dialog } from "./dialog";
import { GlRenderer, DEFAULT_ADJ, SLIDERS, parseAdj, isIdentity, type Adjustments } from "./editor";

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
  private adj: Adjustments = { ...DEFAULT_ADJ };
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
    this.adj = parseAdj(a.adjustments) ?? { ...DEFAULT_ADJ };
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
        this.gl!.render(this.adj);
        this.stage.replaceChildren(this.gl!.canvas);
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
    this.renderRaf = requestAnimationFrame(() => { this.renderRaf = 0; this.gl?.render(this.adj); });
  }

  private setMode(m: "none" | "info" | "edit") {
    if (this.mode === "edit" && m !== "edit") this.saveEdit();
    this.mode = m;
    this.el.classList.toggle("with-side", m !== "none");
    if (m === "edit" && this.cur && this.cur.kind !== "video") this.load();
    else this.renderSide();
  }

  private renderSide() {
    const a = this.cur;
    if (!a || this.mode === "none") { this.side.replaceChildren(); return; }
    if (this.mode === "info") {
      const saved = a.orig_size > 0 ? Math.round(100 * (1 - a.stored_size / a.orig_size)) : 0;
      const rows: [string, string | null][] = [
        ["File", a.filename],
        ["Data", fmtFull(a.taken_at)],
        ["Fotocamera", [a.make, a.model].filter(Boolean).join(" ") || null],
        ["Obiettivo", a.lens],
        ["Dimensioni", a.width && a.height ? `${a.width} × ${a.height} (${((a.width * a.height) / 1e6).toFixed(1)} MP)` : null],
        ["Durata", a.duration_ms ? fmtDuration(a.duration_ms) : null],
        ["Originale", formatBytes(a.orig_size)],
        ["Su disco", `${formatBytes(a.stored_size)}${saved > 0 ? ` (−${saved}%, ${a.codec})` : ""}`],
        ["Versione", a.edited_hash ? "Modificata in Apple Foto" : null],
        ["Posizione", a.lat != null && a.lon != null ? `${a.lat.toFixed(5)}, ${a.lon.toFixed(5)}` : "Nessuna"],
      ];
      const list = h("dl", { class: "info" });
      for (const [k, v] of rows) if (v) list.append(h("dt", {}, k), h("dd", {}, v));
      const geo = h("div", { class: "side-actions" });
      if (a.lat != null && a.lon != null) {
        geo.append(h("button", { class: "btn", onclick: () => { this.close(); this.onShowOnMap(a.lat!, a.lon!); } }, "Mostra sulla mappa"));
      }
      geo.append(h("button", { class: "btn", onclick: () => this.editLocation() }, a.lat != null ? "Modifica posizione" : "Aggiungi posizione"));
      this.side.replaceChildren(h("h3", {}, "Informazioni"), list, geo);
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
        this.gl?.render(this.adj);
      });
      panel.append(h("label", { class: "slider" }, h("span", {}, s.label), val, input));
    }
    panel.append(
      h("h4", {}, "Geometria"),
      h("div", { class: "side-actions" },
        h("button", { class: "btn", onclick: () => { this.adj.rot = (this.adj.rot + 270) % 360; this.gl?.render(this.adj); } }, icon("rotL", 15), "Ruota"),
        h("button", { class: "btn", onclick: () => { this.adj.rot = (this.adj.rot + 90) % 360; this.gl?.render(this.adj); } }, icon("rotR", 15), "Ruota"),
        h("button", { class: "btn", onclick: () => { this.adj.flip = !this.adj.flip; this.gl?.render(this.adj); } }, icon("flip", 15), "Rifletti"),
      ),
      h("div", { class: "side-actions" },
        h("button", { class: "btn", onclick: () => { this.adj = { ...DEFAULT_ADJ }; this.renderSide(); this.gl?.render(this.adj); } }, "Ripristina originale"),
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
    const cur = a.lat != null ? `${a.lat}, ${a.lon}` : "";
    const v = await dialog.prompt("Posizione", cur, { message: "Coordinate «lat, lon» (es. 45.4642, 9.1900). Lascia vuoto per rimuoverla.", placeholder: "45.4642, 9.1900", ok: "Salva" });
    if (v === null) return;
    const m = v.trim().match(/^(-?\d+(?:\.\d+)?)\s*[,; ]\s*(-?\d+(?:\.\d+)?)$/);
    if (v.trim() && !m) { await dialog.alert("Formato non valido", "Esempio: 45.4642, 9.1900"); return; }
    const lat = m ? parseFloat(m[1]) : null, lon = m ? parseFloat(m[2]) : null;
    await api.setLocation([a.id], lat, lon);
    a.lat = lat; a.lon = lon;
    this.changed = true;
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
      case "Escape": this.close(); break;
      case "ArrowLeft": this.go(-1); break;
      case "ArrowRight": this.go(1); break;
      case "f": case "F": this.toggleFav(); break;
      case "i": case "I": this.setMode(this.mode === "info" ? "none" : "info"); break;
      case "e": case "E": this.setMode(this.mode === "edit" ? "none" : "edit"); break;
      case "Backspace": case "Delete": this.trash(); break;
      default: return;
    }
    e.preventDefault();
  }
}
