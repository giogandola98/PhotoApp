// Mappa a globo (MapLibre) con le foto raggruppate: ogni gruppo mostra la
// miniatura di una sua foto e il numero di elementi, come in Apple Foto.
import * as maplibregl from "maplibre-gl";
import type { GeoJSONSource, GeoJSONFeature } from "maplibre-gl";
import type { FeatureCollection, Point } from "geojson";
// MapLibre 6 carica il worker da un file separato: va indicato al bundler.
import workerUrl from "maplibre-gl/dist/maplibre-gl-worker.mjs?url";
import "maplibre-gl/dist/maplibre-gl.css";
import { api, media, h, fmtCoords, type GeoPlace, type MapPoint } from "./api";
import { errorText } from "./errors";
import { dialog } from "./dialog";
import { t } from "./i18n";

const STYLE = "https://tiles.openfreemap.org/styles/liberty";
const CLUSTER_MAX_ZOOM = 17;   // oltre, i gruppi si aprono come elenco di foto
const MAX_MARKERS = 300;       // segnaposto con miniatura al massimo sullo schermo
maplibregl.setWorkerUrl(workerUrl);

export class PhotoMap {
  readonly el: HTMLDivElement;
  private map?: maplibregl.Map;
  private markers = new Map<string, maplibregl.Marker>();
  private points: MapPoint[] = [];
  /** Versione delle modifiche di ogni foto (per la miniatura giusta nei segnaposto). */
  private vers = new Map<number, number>();
  private verQueue = new Map<number, HTMLImageElement[]>();
  private verTimer = 0;
  private syncTimer = 0;
  private epoch = media.epoch;
  onOpenIds: (ids: number[], title: string) => void = () => {};

  constructor() {
    this.el = h("div", { class: "map" });
  }

  async show() {
    const pts = await api.mapPoints();
    // Ricostruisce i dati solo se sono cambiati.
    const changed = pts.length !== this.points.length || pts.some((p, i) => p[0] !== this.points[i][0] || p[1] !== this.points[i][1] || p[2] !== this.points[i][2]);
    this.points = pts;
    // Le foto possono essere state modificate nel frattempo: i segnaposto
    // nuovi rileggono la versione.
    this.vers.clear();
    if (this.epoch !== media.epoch) { this.epoch = media.epoch; this.clearMarkers(); }
    if (!this.map) this.create();
    else if (changed) this.updateData();
    requestAnimationFrame(() => this.map?.resize());
  }

  /** Libera la mappa (WebGL, tessere in memoria); `show()` la ricrea. */
  destroy() {
    clearTimeout(this.syncTimer);
    this.clearMarkers();
    this.map?.remove();
    this.map = undefined;
  }

  private clearMarkers() {
    for (const m of this.markers.values()) m.remove();
    this.markers.clear();
  }

  /** Miniatura di un segnaposto con la versione delle modifiche (lette a gruppi). */
  private setThumb(img: HTMLImageElement, id: number) {
    const v = this.vers.get(id);
    if (v !== undefined) { img.src = media.thumb(id, v, true); return; }
    const q = this.verQueue.get(id);
    if (q) q.push(img); else this.verQueue.set(id, [img]);
    if (this.verTimer) return;
    this.verTimer = window.setTimeout(async () => {
      this.verTimer = 0;
      const queue = this.verQueue;
      this.verQueue = new Map();
      try {
        const d = await api.gridIds([...queue.keys()]);
        for (let i = 0; i < d.n; i++) this.vers.set(d.id(i), d.ver(i));
      } catch { /* versione sconosciuta: miniatura dell'originale */ }
      for (const [qid, imgs] of queue) for (const im of imgs) im.src = media.thumb(qid, this.vers.get(qid) ?? 0, true);
    }, 30);
  }

  private create() {
    const map = new maplibregl.Map({
      container: this.el,
      style: STYLE,
      center: [12.5, 42],
      zoom: 1.6,
      attributionControl: { compact: true },
    });
    this.map = map;
    map.addControl(new maplibregl.NavigationControl({ visualizePitch: true }), "top-right");
    map.on("style.load", () => {
      map.setProjection({ type: "globe" });
      map.addSource("photos", {
        type: "geojson",
        data: this.geojson(),
        cluster: true,
        clusterRadius: 70,
        clusterMaxZoom: CLUSTER_MAX_ZOOM,
      });
      // Layer invisibile: serve solo per interrogare i cluster renderizzati.
      map.addLayer({ id: "photos-hit", type: "circle", source: "photos", paint: { "circle-radius": 1, "circle-opacity": 0 } });
      this.fitAll();
    });
    // Aggiorna i segnaposto a fine movimento e quando i dati sono pronti,
    // non a ogni fotogramma.
    map.on("moveend", () => this.syncSoon());
    map.on("idle", () => this.syncSoon());
    map.on("sourcedata", (e) => { if (e.sourceId === "photos" && e.isSourceLoaded) this.syncSoon(); });
  }

  /** Gli eventi arrivano a raffiche: i segnaposto si aggiornano una volta sola. */
  private syncSoon() {
    clearTimeout(this.syncTimer);
    this.syncTimer = window.setTimeout(() => this.syncMarkers(), 60);
  }

  private geojson(): FeatureCollection {
    return {
      type: "FeatureCollection",
      features: this.points.map(([id, lat, lon]) => ({
        type: "Feature",
        geometry: { type: "Point", coordinates: [lon, lat] },
        properties: { id },
      })),
    };
  }

  private updateData() {
    const src = this.map?.getSource("photos") as GeoJSONSource | undefined;
    // Gli id dei gruppi cambiano con i nuovi dati: si ricreano i segnaposto.
    this.clearMarkers();
    src?.setData(this.geojson());
  }

  /** Centra la mappa su un punto (es. "Mostra sulla mappa"). */
  flyTo(lat: number, lon: number) {
    const go = () => this.map?.flyTo({ center: [lon, lat], zoom: 14, duration: 1200 });
    if (this.map?.isStyleLoaded()) go(); else this.map?.once("idle", go);
  }

  private fitAll() {
    if (!this.map || !this.points.length) return;
    const b = new maplibregl.LngLatBounds();
    for (const [, lat, lon] of this.points) b.extend([lon, lat]);
    this.map.fitBounds(b, { padding: 80, maxZoom: 12, duration: 0 });
  }

  private syncMarkers() {
    const map = this.map;
    if (!map || !map.getSource("photos") || !map.isSourceLoaded("photos")) return;
    // Solo ciò che è sullo schermo, con un tetto al numero di segnaposto.
    const feats = map.queryRenderedFeatures({ layers: ["photos-hit"] });
    const keep = new Set<string>();
    for (const f of feats) {
      if (keep.size >= MAX_MARKERS) break;
      const p = f.properties as Record<string, number>;
      const key = p.cluster ? `c${p.cluster_id}:${p.point_count}` : `p${p.id}`;
      if (keep.has(key)) continue;
      keep.add(key);
      if (this.markers.has(key)) continue;
      const coords = (f.geometry as Point).coordinates as [number, number];
      const marker = new maplibregl.Marker({ element: this.makeMarker(f, p), anchor: "bottom" }).setLngLat(coords).addTo(map);
      this.markers.set(key, marker);
    }
    for (const [k, m] of this.markers) if (!keep.has(k)) { m.remove(); this.markers.delete(k); }
  }

  private makeMarker(f: GeoJSONFeature, p: Record<string, number>): HTMLElement {
    // Decorativa (miniatura dentro il segnaposto): i lettori di schermo la saltano.
    const img = h("img", { draggable: "false", alt: "" });
    const el = h("div", { class: "pin" }, img);
    const src = this.map!.getSource("photos") as GeoJSONSource;
    if (p.cluster) {
      el.append(h("span", { class: "pin-count" }, String(p.point_count)));
      src.getClusterLeaves(p.cluster_id, 1, 0).then((leaves) => {
        const id = leaves[0]?.properties?.id;
        if (id) this.setThumb(img, Number(id));
      }).catch(() => {});
      // Tutte le foto del gruppo, mostrate nella griglia.
      const openCluster = async () => {
        const leaves = await src.getClusterLeaves(p.cluster_id, Math.max(1, p.point_count), 0);
        this.onOpenIds(leaves.map((l) => Number(l.properties?.id)).filter(Number.isFinite), t("map.place"));
      };
      el.addEventListener("click", async (e) => {
        e.stopPropagation();
        const map = this.map;
        if (!map) return;
        const zoom = await src.getClusterExpansionZoom(p.cluster_id);
        const target = (f.geometry as Point).coordinates as [number, number];
        if (zoom <= map.getMaxZoom() && map.getZoom() < CLUSTER_MAX_ZOOM) {
          map.easeTo({ center: target, zoom: Math.min(zoom + 0.5, CLUSTER_MAX_ZOOM + 1) });
        } else {
          openCluster();
        }
      });
      el.addEventListener("dblclick", (e) => { e.stopPropagation(); openCluster(); });
    } else {
      this.setThumb(img, p.id);
      el.addEventListener("click", (e) => { e.stopPropagation(); this.onOpenIds([p.id], t("map.place")); });
    }
    return el;
  }
}

/** Longitudine riportata tra -180 e 180. */
export function wrapLon(lon: number): number {
  return ((((lon + 180) % 360) + 360) % 360) - 180;
}

/**
 * Scelta di una posizione con un clic sulla mappa (o trascinando lo spillo).
 * Restituisce le coordinate, `"remove"` per togliere la posizione, oppure
 * `null` se si annulla.
 */
export function pickLocation(lat: number | null, lon: number | null, canRemove = lat != null): Promise<[number, number] | "remove" | null> {
  // Longitudine sempre tra -180 e 180 (anche un valore vecchio fuori intervallo).
  if (lon != null) lon = wrapLon(lon);
  let picked: [number, number] | null = lat != null && lon != null ? [lat, lon] : null;
  const coords = h("span", { class: "muted pick-coords" });
  const showCoords = () => { coords.textContent = picked ? fmtCoords(picked[0], picked[1]) : t("map.clickToPick"); };
  const box = h("div", { class: "pick-map" });
  const save = h("button", { class: "btn primary", disabled: !picked }, t("common.save"));
  let map: maplibregl.Map | undefined;
  // Ricerca di un indirizzo (OpenStreetMap), solo su Invio o "Cerca".
  const query = h("input", { type: "search", class: "pick-query", placeholder: t("map.searchPlaceholder"), "aria-label": t("map.searchPlaceholder"), autocomplete: "off", "data-own-enter": "" });
  const status = h("div", { class: "muted pick-status", role: "status", "aria-live": "polite" });
  const results = h("ul", { class: "pick-results", "aria-label": t("map.results"), hidden: true });
  const go = h("button", { class: "btn" }, t("map.search"));
  let searchSeq = 0;
  const choose = (p: GeoPlace) => {
    place([p.lat, p.lon]);
    map?.flyTo({ center: [p.lon, p.lat], zoom: Math.max(map.getZoom(), 15) });
    results.replaceChildren();
    results.hidden = true;
    status.textContent = p.name;
    save.focus();
  };
  const search = async () => {
    const q = query.value.trim();
    if (!q) return;
    const n = ++searchSeq;
    // Il fuoco non resta su un pulsante disattivato (finirebbe sul documento).
    if (document.activeElement === go) query.focus();
    go.disabled = true;
    status.textContent = t("map.searching");
    results.replaceChildren();
    results.hidden = true;
    try {
      const found = await api.geocode(q);
      if (n !== searchSeq) return;
      status.textContent = found.length ? t("map.found", { count: found.length }) : t("map.noResults");
      results.hidden = !found.length;
      results.replaceChildren(...found.map((p) => h("li", {}, h("button", { class: "link pick-result", onclick: () => choose(p) }, p.name))));
      if (found.length === 1) choose(found[0]);
      else results.querySelector<HTMLElement>("button")?.focus();
    } catch (e) {
      if (n === searchSeq) status.textContent = t("map.searchFailed", { error: errorText(e) });
    } finally {
      if (n === searchSeq) go.disabled = false;
    }
  };
  go.addEventListener("click", () => void search());
  query.addEventListener("keydown", (e) => {
    // Invio cerca, non salva la finestra.
    if (e.key === "Enter" && !e.isComposing) { e.preventDefault(); if (!go.disabled) void search(); }
  });
  const result = dialog.custom<[number, number] | "remove" | null>((close) => {
    save.addEventListener("click", () => close(picked));
    return {
      title: t("map.title"),
      cls: "pick",
      body: [h("div", { class: "row pick-search" }, query, go), h("div", { class: "muted pick-note" }, t("map.searchNote")), status, results, box],
      buttons: [
        coords,
        canRemove ? { label: t("common.remove"), value: "remove", danger: true } : null,
        { label: t("common.cancel"), value: null },
        save,
      ],
      cancel: null,
      enter: () => picked ?? undefined,
      focus: save.disabled ? query : save,
      onClose: () => map?.remove(),
    };
  });
  map = new maplibregl.Map({
    container: box,
    style: STYLE,
    center: picked ? [picked[1], picked[0]] : [12.5, 42],
    zoom: picked ? 12 : 4,
    attributionControl: { compact: true },
  });
  map.addControl(new maplibregl.NavigationControl({ showCompass: false }), "top-right");
  const marker = new maplibregl.Marker({ draggable: true, color: "#0a84ff" });
  const place = (p: [number, number]) => {
    picked = p;
    marker.setLngLat([p[1], p[0]]).addTo(map!);
    save.disabled = false;
    showCoords();
  };
  if (picked) place(picked);
  // Sulle copie ripetute del mondo maplibre dà longitudini oltre ±180:
  // si riportano nell'intervallo, che il catalogo esige.
  marker.on("dragend", () => { const l = marker.getLngLat().wrap(); place([l.lat, l.lng]); });
  map.on("click", (e) => { const l = e.lngLat.wrap(); place([l.lat, l.lng]); });
  showCoords();
  requestAnimationFrame(() => map?.resize());
  return result;
}
