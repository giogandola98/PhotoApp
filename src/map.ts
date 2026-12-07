// Mappa a globo (MapLibre) con le foto raggruppate: ogni gruppo mostra la
// miniatura di una sua foto e il numero di elementi, come in Apple Foto.
import * as maplibregl from "maplibre-gl";
import type { GeoJSONSource, GeoJSONFeature } from "maplibre-gl";
import type { FeatureCollection, Point } from "geojson";
// MapLibre 6 carica il worker da un file separato: va indicato al bundler.
import workerUrl from "maplibre-gl/dist/maplibre-gl-worker.mjs?url";
import "maplibre-gl/dist/maplibre-gl.css";
import { api, media, h, type MapPoint } from "./api";

const STYLE = "https://tiles.openfreemap.org/styles/liberty";
const CLUSTER_MAX_ZOOM = 17;   // oltre, i gruppi si aprono come elenco di foto
const MAX_MARKERS = 300;       // segnaposto con miniatura al massimo sullo schermo
maplibregl.setWorkerUrl(workerUrl);

export class PhotoMap {
  readonly el: HTMLDivElement;
  private map?: maplibregl.Map;
  private markers = new Map<string, maplibregl.Marker>();
  private points: MapPoint[] = [];
  onOpenIds: (ids: number[], title: string) => void = () => {};

  constructor() {
    this.el = h("div", { class: "map" });
  }

  async show() {
    const pts = await api.mapPoints();
    // Ricostruisce i dati solo se sono cambiati.
    const changed = pts.length !== this.points.length || pts.some((p, i) => p[0] !== this.points[i][0] || p[1] !== this.points[i][1] || p[2] !== this.points[i][2]);
    this.points = pts;
    if (!this.map) this.create();
    else if (changed) this.updateData();
    requestAnimationFrame(() => this.map?.resize());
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
    map.on("moveend", () => this.syncMarkers());
    map.on("idle", () => this.syncMarkers());
    map.on("sourcedata", (e) => { if (e.sourceId === "photos" && e.isSourceLoaded) this.syncMarkers(); });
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
    for (const m of this.markers.values()) m.remove();
    this.markers.clear();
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
    const img = h("img", { draggable: "false" });
    const el = h("div", { class: "pin" }, img);
    const src = this.map!.getSource("photos") as GeoJSONSource;
    if (p.cluster) {
      el.append(h("span", { class: "pin-count" }, String(p.point_count)));
      src.getClusterLeaves(p.cluster_id, 1, 0).then((leaves) => {
        const id = leaves[0]?.properties?.id;
        if (id) img.src = media.thumb(id);
      }).catch(() => {});
      // Tutte le foto del gruppo, mostrate nella griglia.
      const openCluster = async () => {
        const leaves = await src.getClusterLeaves(p.cluster_id, Math.max(1, p.point_count), 0);
        this.onOpenIds(leaves.map((l) => Number(l.properties?.id)).filter(Number.isFinite), "Luogo");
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
      img.src = media.thumb(p.id);
      el.addEventListener("click", (e) => { e.stopPropagation(); this.onOpenIds([p.id], "Luogo"); });
    }
    return el;
  }
}

/**
 * Scelta di una posizione con un clic sulla mappa (o trascinando lo spillo).
 * Restituisce le coordinate, `"remove"` per togliere la posizione, oppure
 * `null` se si annulla.
 */
export function pickLocation(lat: number | null, lon: number | null): Promise<[number, number] | "remove" | null> {
  return new Promise((resolve) => {
    let picked: [number, number] | null = lat != null && lon != null ? [lat, lon] : null;
    const coords = h("span", { class: "muted pick-coords" });
    const showCoords = () => { coords.textContent = picked ? `${picked[0].toFixed(5)}, ${picked[1].toFixed(5)}` : "Fai clic sulla mappa per scegliere il punto"; };
    const box = h("div", { class: "pick-map" });
    const save = h("button", { class: "btn primary", disabled: !picked, onclick: () => done(picked) }, "Salva");
    const back = h("div", { class: "dlg-back" },
      h("div", { class: "dlg pick", role: "dialog" },
        h("h3", {}, "Posizione"),
        box,
        h("div", { class: "dlg-buttons" },
          coords,
          lat != null ? h("button", { class: "btn danger", onclick: () => done("remove") }, "Rimuovi") : null,
          h("button", { class: "btn", onclick: () => done(null) }, "Annulla"),
          save)));
    const map = new maplibregl.Map({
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
      marker.setLngLat([p[1], p[0]]).addTo(map);
      save.disabled = false;
      showCoords();
    };
    if (picked) place(picked);
    marker.on("dragend", () => { const l = marker.getLngLat(); place([l.lat, l.lng]); });
    map.on("click", (e) => place([e.lngLat.lat, e.lngLat.lng]));
    showCoords();
    const onKey = (e: KeyboardEvent) => { if (e.key === "Escape") { e.stopPropagation(); done(null); } };
    function done(v: [number, number] | "remove" | null) {
      document.removeEventListener("keydown", onKey, true);
      map.remove();
      back.remove();
      resolve(v);
    }
    document.addEventListener("keydown", onKey, true);
    document.body.append(back);
    requestAnimationFrame(() => map.resize());
  });
}
