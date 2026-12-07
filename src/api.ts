// Ponte verso il backend Rust (comandi Tauri) e URL del protocollo media://.
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** [id, takenAt, width, height, kind, favorite, live, adjVersion] */
export type GridItem = [number, number, number, number, "image" | "raw" | "video", boolean, boolean, number];
export type MapPoint = [number, number, number]; // id, lat, lon

export interface Stats {
  assets: number;
  photos: number;
  videos: number;
  raws: number;
  orig_bytes: number;
  stored_bytes: number;
  geotagged: number;
}
export interface LibraryInfo { path: string; stats: Stats }
export interface Album { id: number; name: string; parent_id: number | null; is_folder: boolean; count: number; cover: number | null }
export interface AssetDetail {
  id: number; hash: string; kind: string; filename: string; ext: string;
  width: number | null; height: number | null; taken_at: number;
  lat: number | null; lon: number | null; make: string | null; model: string | null; lens: string | null;
  duration_ms: number | null; favorite: boolean; codec: string; orig_size: number; stored_size: number;
  live_video_id: number | null; edited_hash: string | null; edited_ext: string | null;
  orientation: number | null; adjustments: string | null;
}
export interface Progress {
  phase: string; total: number; done: number; imported: number; duplicates: number; failed: number;
  bytes_in: number; bytes_stored: number; current: string; errors: string[]; skipped: number;
}
export interface AppleReport { progress: Progress; missing_originals: number; albums: number; live_photos: number; edited: number; missing_examples: string[] }
export interface ExportReport { done: number; errors: string[] }
export interface Editor { id: string; name: string; path: string }

export type FilterName = "all" | "favorites" | "videos" | "raw" | "hidden" | "trash";

export const api = {
  purge: (ids: number[]) => invoke<[number, number]>("purge", { ids }),
  emptyTrash: () => invoke<[number, number]>("empty_trash"),
  gridIds: (ids: number[]) => invoke<GridItem[]>("grid_ids", { ids }),
  libraryInfo: () => invoke<LibraryInfo | null>("library_info").then(withLib),
  defaultLibraryPath: () => invoke<string>("default_library_path"),
  /** Ultima libreria usata che ora non è raggiungibile (disco scollegato). */
  offlineLibrary: () => invoke<string | null>("offline_library"),
  appleLibraryPath: () => invoke<string | null>("apple_library_path"),
  /** `create=false`: errore se il percorso non è già una libreria. */
  openLibrary: (path: string, create = true) => invoke<LibraryInfo>("open_library", { path, create }).then(withLib),
  grid: (filter: FilterName, album?: number) => invoke<GridItem[]>("grid", { filter, album: album ?? null }),
  mapPoints: () => invoke<MapPoint[]>("map_points"),
  asset: (id: number) => invoke<AssetDetail>("asset", { id }),
  albums: () => invoke<Album[]>("albums"),
  createAlbum: (name: string, parent?: number | null, folder = false) => invoke<number>("create_album", { name, parent: parent ?? null, folder }),
  renameAlbum: (id: number, name: string) => invoke<void>("rename_album", { id, name }),
  deleteAlbum: (id: number) => invoke<void>("delete_album", { id }),
  addToAlbum: (album: number, ids: number[]) => invoke<void>("add_to_album", { album, ids }),
  removeFromAlbum: (album: number, ids: number[]) => invoke<void>("remove_from_album", { album, ids }),
  setFavorite: (ids: number[], value: boolean) => invoke<void>("set_favorite", { ids, value }),
  setHidden: (ids: number[], value: boolean) => invoke<void>("set_hidden", { ids, value }),
  trash: (ids: number[], restore = false) => invoke<void>("trash", { ids, restore }),
  setAdjustments: (id: number, json: string | null) => invoke<void>("set_adjustments", { id, json }),
  setLocation: (ids: number[], lat: number | null, lon: number | null) => invoke<void>("set_location", { ids, lat, lon }),
  importFolder: (path: string) => invoke<Progress>("import_folder", { path }),
  importApple: (path?: string | null) => invoke<AppleReport>("import_apple", { path: path ?? null }),
  cancelImport: () => invoke<void>("cancel_import"),
  export: (ids: number[], dest: string) => invoke<ExportReport>("export", { ids, dest }),
  exportEdited: (ids: number[], dest: string) => invoke<ExportReport>("export_edited", { ids, dest }),
  verify: () => invoke<string[]>("verify"),
  externalEditors: () => invoke<Editor[]>("external_editors"),
  openInEditor: (id: number, editor: string) => invoke<void>("open_in_editor", { id, editor }),
  onImportProgress: (cb: (p: Progress) => void): Promise<UnlistenFn> =>
    listen<Progress>("import-progress", (e) => cb(e.payload)),
};

// Su Windows (WebView2) i protocolli custom sono esposti come http://<nome>.localhost.
const isWindows = navigator.userAgent.includes("Windows");
let libToken = "0";
function withLib<T extends LibraryInfo | null>(i: T): T {
  if (i) media.setLibrary(i.path);
  return i;
}
const base = isWindows ? "http://media.localhost/" : "media://localhost/";
export const media = {
  // `l` distingue le librerie (gli id ripartono da 1 in ognuna) e `v` la
  // versione: la cache del webview non mostra mai contenuti vecchi.
  thumb: (id: number, ver = 0) => `${base}thumb/${id}?l=${libToken}&v=${ver}`,
  view: (id: number, ver = "") => `${base}view/${id}?l=${libToken}&v=${ver.slice(0, 12)}`,
  video: (id: number) => `${base}video/${id}?l=${libToken}`,
  /** Da chiamare quando si apre una libreria. */
  setLibrary(path: string) {
    let x = 5381;
    for (let i = 0; i < path.length; i++) x = ((x * 33) ^ path.charCodeAt(i)) >>> 0;
    libToken = x.toString(36);
  },
};

/** Numero intero con separatori delle migliaia. */
export const fmtInt = (n: number) => n.toLocaleString("it-IT");

export function formatBytes(n: number): string {
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return `${n.toFixed(i ? 1 : 0)} ${u[i]}`;
}

/** taken_at è l'ora locale "naive" in secondi: si formatta come UTC per non spostarla. */
export function dateOf(ts: number): Date {
  return new Date(ts * 1000);
}
const monthFmt = new Intl.DateTimeFormat("it-IT", { month: "long", year: "numeric", timeZone: "UTC" });
const fullFmt = new Intl.DateTimeFormat("it-IT", { weekday: "long", day: "numeric", month: "long", year: "numeric", hour: "2-digit", minute: "2-digit", timeZone: "UTC" });
const cap = (s: string) => s.charAt(0).toUpperCase() + s.slice(1);
export const fmtMonth = (ts: number) => cap(monthFmt.format(dateOf(ts)));
export const fmtFull = (ts: number) => cap(fullFmt.format(dateOf(ts)));
export function fmtDuration(ms: number): string {
  const s = Math.round(ms / 1000);
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

/** Piccolo helper per creare elementi DOM. */
export function h<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  props: Partial<Record<string, unknown>> = {},
  ...children: (Node | string | null | undefined | false)[]
): HTMLElementTagNameMap[K] {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (v == null || v === false) continue;
    if (k.startsWith("on") && typeof v === "function") el.addEventListener(k.slice(2).toLowerCase(), v as EventListener);
    else if (k === "class") el.className = String(v);
    else if (k === "style") el.setAttribute("style", String(v));
    else if (k in el && typeof v !== "string") (el as unknown as Record<string, unknown>)[k] = v;
    else el.setAttribute(k, v === true ? "" : String(v));
  }
  for (const c of children) if (c != null && c !== false) el.append(c);
  return el;
}
