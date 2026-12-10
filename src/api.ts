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
export type AlbumSort = "newest" | "oldest" | "manual";
export interface Album { id: number; name: string; parent_id: number | null; is_folder: boolean; count: number; cover: number | null; sort: AlbumSort }
export interface AssetDetail {
  id: number; hash: string; kind: string; filename: string; ext: string;
  width: number | null; height: number | null; taken_at: number;
  lat: number | null; lon: number | null; make: string | null; model: string | null; lens: string | null;
  duration_ms: number | null; favorite: boolean; codec: string; orig_size: number; stored_size: number;
  live_video_id: number | null; edited_hash: string | null; edited_ext: string | null;
  orientation: number | null; adjustments: string | null;
  tz_offset: number | null; title: string | null; caption: string | null;
  hidden: boolean; screenshot: boolean; shot: ShotInfo; exif_read: boolean; has_apple_edit: boolean;
}
export interface ShotInfo { iso: number | null; exposure: number | null; fnumber: number | null; focal: number | null }
export interface BackupInfo { name: string; size: number }
export interface Progress {
  phase: string; total: number; done: number; imported: number; duplicates: number; failed: number;
  bytes_in: number; bytes_stored: number; current: string; errors: string[]; skipped: number;
  log_file: string | null;
}
export interface AppleReport { progress: Progress; missing_originals: number; albums: number; live_photos: number; edited: number; missing_examples: string[] }
export interface ExportOptions {
  format: "original" | "jpeg" | "png"; apply_edits: boolean; quality: number; max_side: number | null;
  folders: "flat" | "date" | "album"; xmp: boolean; set_mtime: boolean; live_video: boolean;
}
export interface ExportProgress { total: number; done: number; current: string; errors: string[]; cancelled: boolean }
export interface Editor { id: string; name: string; path: string }
export interface Person { id: number; name: string | null; count: number; face: number }
export interface FaceInfo { id: number; rect: [number, number, number, number]; person_id: number | null; name: string | null }
export interface FacesStatus { enabled: boolean; ready: boolean; running: boolean; done: number; total: number; models_mb: number }
export interface FacesProgress { phase: "download" | "scan" | "done" | "error"; done: number; total: number; message: string | null }

export type FilterName = "all" | "favorites" | "videos" | "raw" | "screenshots" | "hidden" | "trash";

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
  search: (query: string) => invoke<GridItem[]>("search", { query }),
  shotInfo: (id: number) => invoke<ShotInfo>("shot_info", { id }),
  setText: (id: number, title: string | null, caption: string | null) => invoke<void>("set_text", { id, title, caption }),
  /** `at`: nuova data (ora locale "ingenua", secondi); altrimenti `shift` secondi. */
  setTakenAt: (ids: number[], at: number | null, shift = 0) => invoke<void>("set_taken_at", { ids, at, shift }),
  setScreenshot: (ids: number[], value: boolean) => invoke<void>("set_screenshot", { ids, value }),
  backups: () => invoke<BackupInfo[]>("backups"),
  backupNow: () => invoke<string>("backup_now"),
  restoreBackup: (name: string) => invoke<LibraryInfo>("restore_backup", { name }).then(withLib),
  asset: (id: number) => invoke<AssetDetail>("asset", { id }),
  albums: () => invoke<Album[]>("albums"),
  createAlbum: (name: string, parent?: number | null, folder = false) => invoke<number>("create_album", { name, parent: parent ?? null, folder }),
  renameAlbum: (id: number, name: string) => invoke<void>("rename_album", { id, name }),
  deleteAlbum: (id: number) => invoke<void>("delete_album", { id }),
  moveAlbum: (id: number, parent: number | null) => invoke<void>("move_album", { id, parent }),
  setAlbumSort: (album: number, sort: AlbumSort) => invoke<void>("set_album_sort", { album, sort }),
  reorderAlbum: (album: number, ids: number[], before: number | null) => invoke<void>("reorder_album", { album, ids, before }),
  setAlbumCover: (album: number, asset: number | null) => invoke<void>("set_album_cover", { album, asset }),
  setUseOriginal: (id: number, value: boolean) => invoke<void>("set_use_original", { id, value }),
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
  reveal: (path: string) => invoke<void>("reveal", { path }),
  checkUpdate: () => invoke<{ version: string; notes: string | null } | null>("check_update"),
  installUpdate: () => invoke<void>("install_update"),
  onUpdateProgress: (cb: (got: number, total: number | null) => void): Promise<UnlistenFn> =>
    listen<[number, number | null]>("update-progress", (e) => cb(e.payload[0], e.payload[1])),
  export: (ids: number[], dest: string, options: ExportOptions) => invoke<ExportProgress>("export", { ids, dest, options }),
  cancelExport: () => invoke<void>("cancel_export"),
  onExportProgress: (cb: (p: ExportProgress) => void): Promise<UnlistenFn> => listen<ExportProgress>("export-progress", (e) => cb(e.payload)),
  verify: () => invoke<string[]>("verify"),
  orphans: () => invoke<[number, number]>("orphans"),
  recoverOrphans: () => invoke<Progress>("recover_orphans"),
  deleteOrphans: () => invoke<[number, number]>("delete_orphans"),
  onIntegrityWarning: (cb: (bad: number) => void): Promise<UnlistenFn> => listen<number>("integrity-warning", (e) => cb(e.payload)),
  externalEditors: () => invoke<Editor[]>("external_editors"),
  openInEditor: (id: number, editor: string) => invoke<void>("open_in_editor", { id, editor }),
  facesStatus: () => invoke<FacesStatus>("faces_status"),
  facesEnable: (enabled: boolean) => invoke<void>("faces_enable", { enabled }),
  onFacesProgress: (cb: (p: FacesProgress) => void): Promise<UnlistenFn> => listen<FacesProgress>("faces-progress", (e) => cb(e.payload)),
  persons: () => invoke<Person[]>("persons"),
  personGrid: (id: number) => invoke<GridItem[]>("person_grid", { id }),
  /** Restituisce l'id della persona (diverso se unita a una con lo stesso nome). */
  namePerson: (id: number, name: string | null) => invoke<number>("name_person", { id, name }),
  mergePersons: (from: number, into: number) => invoke<void>("merge_persons", { from, into }),
  hidePerson: (id: number, hidden: boolean) => invoke<void>("hide_person", { id, hidden }),
  assetFaces: (id: number) => invoke<FaceInfo[]>("asset_faces", { id }),
  setFacePerson: (face: number, person: number | null, name: string | null = null) => invoke<void>("set_face_person", { face, person, name }),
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
  /** `small`: miniatura da 256 px per celle piccole. */
  thumb: (id: number, ver = 0, small = false) => `${base}thumb/${id}?l=${libToken}&v=${ver}${small ? "&s=1" : ""}`,
  view: (id: number, ver = "") => `${base}view/${id}?l=${libToken}&v=${ver.slice(0, 12)}`,
  video: (id: number) => `${base}video/${id}?l=${libToken}`,
  face: (id: number) => `${base}face/${id}?l=${libToken}`,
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
/** Data per un campo di testo: "AAAA-MM-GG HH:MM". */
export const fmtInputDate = (ts: number) => new Date(ts * 1000).toISOString().slice(0, 16).replace("T", " ");
/** Interpreta "AAAA-MM-GG[ HH:MM[:SS]]" come ora locale "ingenua" (secondi). */
export function parseInputDate(v: string): number | null {
  const m = v.trim().match(/^(\d{4})-(\d{1,2})-(\d{1,2})(?:[ T](\d{1,2}):(\d{2})(?::(\d{2}))?)?$/);
  if (!m || +m[2] < 1 || +m[2] > 12 || +m[3] < 1 || +m[3] > 31 || +(m[4] ?? 0) > 23) return null;
  return Date.UTC(+m[1], +m[2] - 1, +m[3], +(m[4] ?? 0), +(m[5] ?? 0), +(m[6] ?? 0)) / 1000;
}
/** Dati di scatto in una riga: "ISO 100 · 1/250 s · f/2,8 · 35 mm". */
export function fmtShot(s: ShotInfo): string | null {
  const parts: string[] = [];
  if (s.iso) parts.push(`ISO ${s.iso}`);
  if (s.exposure) parts.push(s.exposure >= 1 ? `${+s.exposure.toFixed(1)} s` : `1/${Math.round(1 / s.exposure)} s`);
  if (s.fnumber) parts.push(`f/${s.fnumber.toFixed(1).replace(".0", "").replace(".", ",")}`);
  if (s.focal) parts.push(`${Math.round(s.focal)} mm`);
  return parts.length ? parts.join(" · ") : null;
}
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
