// Bridge to the Rust backend (Tauri commands) and media:// protocol URLs.
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { locale, t } from "./i18n";

/**
 * Grid items in binary format (16 bytes each, little-endian):
 * 0 f64 taken_at, 8 u32 id, 12 u16 edit version, 14 u8 flags
 * (bits 0-1 kind: 0 photo, 1 RAW, 2 video; bit 2 favorite; bit 3 Live Photo).
 * No object per item: even 500 000 photos are 8 MB of arrays.
 */
export class GridData {
  readonly n: number;
  readonly buf: ArrayBuffer;
  private f64: Float64Array;
  private u32: Uint32Array;
  private u16: Uint16Array;
  private u8: Uint8Array;
  constructor(buf: ArrayBuffer) {
    this.n = Math.floor(buf.byteLength / 16);
    this.buf = buf;
    this.f64 = new Float64Array(buf, 0, this.n * 2);
    this.u32 = new Uint32Array(buf, 0, this.n * 4);
    this.u16 = new Uint16Array(buf, 0, this.n * 8);
    this.u8 = new Uint8Array(buf, 0, this.n * 16);
  }
  static empty() { return new GridData(new ArrayBuffer(0)); }
  /** From the backend response (raw bytes). */
  static from(raw: unknown): GridData {
    if (raw instanceof ArrayBuffer) return new GridData(raw);
    if (ArrayBuffer.isView(raw)) {
      const v = new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength);
      return new GridData(v.slice().buffer);
    }
    return GridData.empty();
  }
  takenAt(i: number) { return this.f64[2 * i]; }
  id(i: number) { return this.u32[4 * i + 2]; }
  ver(i: number) { return this.u16[8 * i + 6]; }
  flags(i: number) { return this.u8[16 * i + 14]; }
  setFav(i: number, v: boolean) {
    const k = 16 * i + 14;
    this.u8[k] = v ? this.u8[k] | 4 : this.u8[k] & ~4;
  }
  /** Copies item `j` of `other` over item `i` (same id, updated data). */
  copyFrom(i: number, other: GridData, j: number) {
    this.u8.set(other.u8.subarray(16 * j, 16 * j + 16), 16 * i);
  }
  /** New list with only the items for which `keep` is true (order unchanged). */
  filter(keep: (i: number) => boolean): GridData {
    const out = new Uint32Array(this.n * 4);
    let m = 0;
    for (let i = 0; i < this.n; i++) {
      if (!keep(i)) continue;
      out.set(this.u32.subarray(4 * i, 4 * i + 4), 4 * m);
      m++;
    }
    return new GridData(out.buffer.slice(0, m * 16));
  }
  /** List of ids (plain array: used by the viewer and by reordering). */
  ids(): number[] {
    const out = new Array<number>(this.n);
    for (let i = 0; i < this.n; i++) out[i] = this.u32[4 * i + 2];
    return out;
  }
}
/** Light and color proposed by auto enhance (same names as the sliders). */
export interface AutoAdj {
  exposure: number; contrast: number; highlights: number; shadows: number; whites: number; blacks: number;
  temp: number; tint: number; vibrance: number;
}
export interface AutoReport { total: number; done: number; skipped: number; failed: number; errors: string[]; cancelled: boolean }
export interface GeoPlace { name: string; lat: number; lon: number }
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
export interface LibraryInfo {
  path: string; stats: Stats;
  /** Changes when cached content is no longer valid (restore, deletion, verification). */
  cache_gen: number;
}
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
  /** Imported files whose copy in the library does not match the original. */
  unverified: string[];
  /** Import interrupted with Stop. */
  cancelled: boolean;
  /** Photos already in the trash, back in the library because imported again. */
  restored: number;
  /** Orphan originals recovery: unrecognized files. */
  unrecognized: number;
  /** Damaged or missing originals in the library rewritten from the source. */
  repaired: number;
  /** Source folders that could not be read. */
  unreadable: number;
  /** Their messages (the first ones). */
  unreadable_dirs: string[];
  /** Warnings about the import as a whole (backup not made, log not written…). */
  warnings: string[];
}
export interface RebuildProgress { phase: "verify" | "caches"; done: number; total: number }
export interface AppleReport { progress: Progress; missing_originals: number; albums: number; live_photos: number; edited: number; missing_examples: string[];
  /** Photos library files that belong to no item (not imported). */
  unmatched: string[] }
export interface ExportOptions {
  format: "original" | "jpeg" | "png";
  /** Original, edited version where there is one, or both ("<name> (edited).<ext>" next to the original). */
  version: "original" | "edited" | "both";
  quality: number; max_side: number | null;
  folders: "flat" | "date" | "album"; xmp: boolean; set_mtime: boolean; live_video: boolean;
}
export interface OfflineLibrary { path: string; error: string | null;
  /** Known reason: catalog locked by another app or created by a newer version (restoring does not help). */
  kind: "locked" | "too_new" | null }
export interface RebuildReport {
  checked: number;
  /** The first ones (at most 500); the total is in `bad_count`. */
  bad: string[]; bad_count: number;
  /** The first ones (at most 500); the total is in `unreadable_count`. */
  unreadable: string[]; unreadable_count: number;
  log_file: string | null;
  /** Results not saved in the catalog: the reason. */
  mark_error: string | null;
  /** The log could not be written: the reason (`log_file` is null). */
  log_error: string | null;
  cancelled: boolean;
}
export interface ExportProgress { total: number; done: number; current: string;
  /** The first errors: only in the final report (empty in updates). */
  errors: string[];
  /** Total failed items. */
  failed: number;
  cancelled: boolean;
  /** Preparation phase (choosing names): `done` counts the prepared items. */
  preparing: boolean }
export interface Editor { id: string; name: string; path: string }
export interface Person { id: number; name: string | null; count: number; face: number }
export interface FaceInfo { id: number; rect: [number, number, number, number]; person_id: number | null; name: string | null }
export interface FacesStatus { enabled: boolean; ready: boolean; running: boolean; done: number; total: number; models_mb: number }
export interface FacesProgress { phase: "download" | "scan" | "done" | "error"; done: number; total: number; message: string | null }

/** Configuration of an S3 destination (no secrets; see photobackup::s3::S3Config). */
export interface S3Config {
  endpoint: string;
  region: string;
  bucket: string;
  prefix: string;
  path_style: boolean;
  access_key: string;
  allow_http: boolean;
}
/** New encrypted or S3 destination (see `backup_add_remote`). Secrets only go to Rust. */
export interface NewRemote {
  kind: "folder-encrypted" | "s3";
  path?: string;
  s3?: S3Config;
  s3Secret?: string;
  encrypt: boolean;
  password?: string;
}
/** Where to restore from (see `backup_restore_open`): configured destination or one given now. */
export interface RestoreFrom {
  dest?: string;
  kind?: "folder-encrypted" | "s3";
  path?: string;
  s3?: S3Config;
  s3Secret?: string;
  password?: string;
  /** Path of the recovery key file: Rust reads it. */
  recoveryFile?: string;
}
/** Contents of an opened backup (photobackup::restore::Summary). */
export interface RestoreSummary { encrypted: boolean; updated_at: number; complete: boolean; objects: number; bytes: number }
export interface RestoreProgress { phase: "catalog" | "originals" | "edits" | "verify"; done: number; total: number; bytes: number }
export interface RestoreReport { originals: number; edits: number; bytes: number; missing: number; failed: string[]; skipped: number; cancelled: boolean }
export interface RestoreDone { path: string; report: RestoreReport }
/** Backup destination, with its status (see src-tauri/src/backup.rs). */
export interface BackupDest {
  id: string;
  /** "folder", "folder-encrypted" or "s3". */
  kind: string;
  name: string;
  /** `recipient`: public key of the encrypted backup (never secret). */
  config: { path?: string; s3?: S3Config; recipient?: string };
  cloud: boolean;
  enabled: boolean;
  created_at: number;
  last_ok: number | null;
  last_error: string | null;
  last_error_at: number | null;
  failures: number;
  remaining: number | null;
  pending_deletes: number;
  reachable: boolean | null;
  running: boolean;
  /** Another installation writes here: date of its last run. */
  take_over: number | null;
  age: "ok" | "warn" | "alarm";
}
export interface BackupProgress { dest: string; phase: "snapshot" | "originals" | "edits" | "finish" | "cleanup"; done: number; total: number; bytes: number }

export type FilterName = "all" | "favorites" | "videos" | "raw" | "screenshots" | "hidden" | "trash";

export const api = {
  purge: (ids: number[]) => invoke<[number, number]>("purge", { ids }),
  emptyTrash: () => invoke<[number, number]>("empty_trash"),
  gridIds: (ids: number[]) => invoke<unknown>("grid_ids", { ids }).then(GridData.from),
  libraryInfo: () => invoke<LibraryInfo | null>("library_info").then(withLib),
  defaultLibraryPath: () => invoke<string>("default_library_path"),
  /** Last used library that is not open now: unreachable (disk
   * disconnected, `error` null) or not openable (with the reason). */
  offlineLibrary: () => invoke<OfflineLibrary | null>("offline_library"),
  /** Catalog backups of a library that does not open. */
  libraryBackups: (path: string) => invoke<BackupInfo[]>("library_backups", { path }),
  restoreLibraryBackup: (path: string, name: string) => invoke<LibraryInfo>("restore_library_backup", { path, name }).then(withLib),
  appleLibraryPath: () => invoke<string | null>("apple_library_path"),
  /** `create=false`: error if the path is not already a library. */
  openLibrary: (path: string, create = true) => invoke<LibraryInfo>("open_library", { path, create }).then(withLib),
  grid: (filter: FilterName, album?: number) => invoke<unknown>("grid", { filter, album: album ?? null }).then(GridData.from),
  mapPoints: () => invoke<MapPoint[]>("map_points"),
  search: (query: string) => invoke<unknown>("search", { query }).then(GridData.from),
  shotInfo: (id: number) => invoke<ShotInfo>("shot_info", { id }),
  setText: (id: number, title: string | null, caption: string | null) => invoke<void>("set_text", { id, title, caption }),
  /** `at`: new date ("naive" local time, seconds); otherwise `shift` seconds. */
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
  /** `force`: import even if the estimate says free space is not enough. */
  importFolder: (path: string, force = false) => invoke<Progress>("import_folder", { path, force }),
  importApple: (path?: string | null, force = false) => invoke<AppleReport>("import_apple", { path: path ?? null, force }),
  cancelImport: () => invoke<void>("cancel_import"),
  reveal: (path: string) => invoke<void>("reveal", { path }),
  checkUpdate: () => invoke<{ version: string; notes: string | null } | null>("check_update"),
  installUpdate: (version: string) => invoke<void>("install_update", { version }),
  onUpdateProgress: (cb: (got: number, total: number | null) => void): Promise<UnlistenFn> =>
    listen<[number, number | null]>("update-progress", (e) => cb(e.payload[0], e.payload[1])),
  export: (ids: number[], dest: string, options: ExportOptions) => invoke<ExportProgress>("export", { ids, dest, options }),
  cancelExport: () => invoke<void>("cancel_export"),
  /** Automatic adjustments for the editor (not saved). */
  autoAdjust: (id: number, geometry: string | null) => invoke<AutoAdj>("auto_adjust", { id, geometry }),
  /** Auto enhance saved for each item; progress via `onAutoProgress`. */
  autoAdjustMany: (ids: number[]) => invoke<AutoReport>("auto_adjust_many", { ids }),
  cancelAutoAdjust: () => invoke<void>("cancel_auto_adjust"),
  onAutoProgress: (cb: (done: number, total: number) => void): Promise<UnlistenFn> =>
    listen<[number, number]>("auto-progress", (e) => cb(e.payload[0], e.payload[1])),
  onExportProgress: (cb: (p: ExportProgress) => void): Promise<UnlistenFn> => listen<ExportProgress>("export-progress", (e) => cb(e.payload)),
  /** Verifies all originals and, with `regenerate`, regenerates previews and thumbnails. */
  rebuildLibrary: (regenerate: boolean) => invoke<RebuildReport>("rebuild_library", { regenerate }),
  cancelRebuild: () => invoke<void>("cancel_rebuild"),
  onRebuildProgress: (cb: (p: RebuildProgress) => void): Promise<UnlistenFn> => listen<RebuildProgress>("rebuild-progress", (e) => cb(e.payload)),
  /** Exports the whole library (originals, folders by date, .xmp, Live
   * videos; with `edited` also the edited versions). */
  exportLibrary: (dest: string, edited: boolean) => invoke<ExportProgress>("export_library", { dest, edited }),
  /** Native menu bar item, with its id (see src-tauri/src/menu.rs). */
  onMenuAction: (cb: (id: string) => void): Promise<UnlistenFn> => listen<string>("menu-action", (e) => cb(e.payload)),
  orphans: () => invoke<[number, number]>("orphans"),
  recoverOrphans: () => invoke<Progress>("recover_orphans"),
  deleteOrphans: () => invoke<[number, number]>("delete_orphans"),
  /** Opens a web address in the system browser. */
  openExternal: (url: string) => invoke<void>("open_external", { url }),
  /** Quit requested with a job in progress: ask for confirmation. */
  onQuitRequested: (cb: () => void): Promise<UnlistenFn> => listenVoid("quit-requested", cb),
  quitApp: () => invoke<void>("quit_app"),
  externalEditors: () => invoke<Editor[]>("external_editors"),
  openInEditor: (id: number, editor: string) => invoke<void>("open_in_editor", { id, editor }),
  /** Addresses or places found (OpenStreetMap), at most 5. */
  geocode: (query: string) => invoke<GeoPlace[]>("geocode", { query }),
  /**
   * Shares an item (RAW and edited photos as JPEG with the edits).
   * `rect`: the button, in CSS pixels, to anchor the share sheet.
   */
  shareAsset: (id: number, rect: { x: number; y: number; w: number; h: number }) => invoke<void>("share_asset", { id, ...rect }),
  backupDestinations: () => invoke<BackupDest[]>("backup_destinations"),
  backupAddFolder: (path: string) => invoke<BackupDest[]>("backup_add_folder", { path }),
  backupAddRemote: (req: NewRemote) => invoke<BackupDest[]>("backup_add_remote", { req }),
  backupS3Protection: (id: string) => invoke<boolean | null>("backup_s3_protection", { id }),
  backupRestoreOpen: (req: RestoreFrom) => invoke<RestoreSummary>("backup_restore_open", { req }),
  backupRestoreRun: (folder: string) => invoke<RestoreDone>("backup_restore_run", { folder }),
  backupRestoreCancel: () => invoke<void>("backup_restore_cancel"),
  backupRestoreForget: () => invoke<void>("backup_restore_forget"),
  onRestoreProgress: (cb: (p: RestoreProgress) => void): Promise<UnlistenFn> => listen<RestoreProgress>("restore-progress", (e) => cb(e.payload)),
  backupRemove: (id: string) => invoke<BackupDest[]>("backup_remove", { id }),
  backupSetEnabled: (id: string, enabled: boolean) => invoke<BackupDest[]>("backup_set_enabled", { id, enabled }),
  backupSetCloud: (id: string, cloud: boolean) => invoke<BackupDest[]>("backup_set_cloud", { id, cloud }),
  /** A run right now (all destinations if `id` is null), with the user's confirmations. */
  backupRunNow: (id: string | null, c: { takeOver?: boolean; restart?: boolean; confirmDeletes?: boolean } = {}) =>
    invoke<void>("backup_run_now", { id, takeOver: !!c.takeOver, restart: !!c.restart, confirmDeletes: !!c.confirmDeletes }),
  backupCancel: () => invoke<void>("backup_cancel"),
  onBackupProgress: (cb: (p: BackupProgress) => void): Promise<UnlistenFn> => listen<BackupProgress>("backup-progress", (e) => cb(e.payload)),
  /** Destination status changed (run started or finished, disk connected…). */
  onBackupStatus: (cb: () => void): Promise<UnlistenFn> => listenVoid("backup-status", cb),
  facesStatus: () => invoke<FacesStatus>("faces_status"),
  facesEnable: (enabled: boolean) => invoke<void>("faces_enable", { enabled }),
  /** The library could not be reopened: switch to the "cannot open" screen. */
  onLibraryOffline: (cb: () => void): Promise<UnlistenFn> => listenVoid("library-offline", cb),
  onFacesProgress: (cb: (p: FacesProgress) => void): Promise<UnlistenFn> => listen<FacesProgress>("faces-progress", (e) => cb(e.payload)),
  persons: () => invoke<Person[]>("persons"),
  personGrid: (id: number) => invoke<unknown>("person_grid", { id }).then(GridData.from),
  /** Removes the person from the faces of these photos ("not this person"). */
  removeFromPerson: (person: number, assets: number[]) => invoke<void>("remove_from_person", { person, assets }),
  /** Returns the person's id (different if merged into one with the same name). */
  namePerson: (id: number, name: string | null) => invoke<number>("name_person", { id, name }),
  mergePersons: (from: number, into: number) => invoke<void>("merge_persons", { from, into }),
  hidePerson: (id: number, hidden: boolean) => invoke<void>("hide_person", { id, hidden }),
  assetFaces: (id: number) => invoke<FaceInfo[]>("asset_faces", { id }),
  setFacePerson: (face: number, person: number | null, name: string | null = null) => invoke<void>("set_face_person", { face, person, name }),
  /** Warnings about the open library (already translated): file system without locks, failing automatic backups. */
  libraryWarnings: () => invoke<string[]>("library_warnings"),
  onLibraryWarning: (cb: (msg: string) => void): Promise<UnlistenFn> => listen<string>("library-warning", (e) => cb(e.payload)),
  onImportProgress: (cb: (p: Progress) => void): Promise<UnlistenFn> =>
    listen<Progress>("import-progress", (e) => cb(e.payload)),
};

// On Windows (WebView2) custom protocols are exposed as http://<name>.localhost.
const isWindows = navigator.userAgent.includes("Windows");
let libToken = "0";
function withLib<T extends LibraryInfo | null>(i: T): T {
  if (i) media.setLibrary(i.path, i.cache_gen ?? 0);
  return i;
}
/** Revision of how thumbnails and faces are generated (see `media`). */
const THUMB_REV = 2;
const base = isWindows ? "http://media.localhost/" : "media://localhost/";
export const media = {
  // `l` tells libraries apart (ids restart from 1 in each) and `v` is the
  // version: the webview cache never shows stale content. `c` changes when
  // the way thumbnails and faces are generated changes (in 0.1.6:
  // thumbnails with adjustments and green-striped faces from 0.1.4–0.1.5).
  /** `small`: 256 px thumbnail for small cells. */
  thumb: (id: number, ver = 0, small = false, retry = 0) => `${base}thumb/${id}?l=${libToken}&c=${THUMB_REV}&v=${ver}${small ? "&s=1" : ""}${retry ? `&r=${retry}` : ""}`,
  view: (id: number, ver = "") => `${base}view/${id}?l=${libToken}&v=${ver.slice(0, 12)}`,
  video: (id: number) => `${base}video/${id}?l=${libToken}`,
  face: (id: number) => `${base}face/${id}?l=${libToken}&c=${THUMB_REV}`,
  /**
   * Grows at every change of library or cache generation: whoever holds
   * already loaded images (grid, map, people) requests them again.
   */
  epoch: 0,
  /** To be called when a library is opened (or `cache_gen` changes). */
  setLibrary(path: string, gen: number) {
    let x = 5381;
    for (let i = 0; i < path.length; i++) x = ((x * 33) ^ path.charCodeAt(i)) >>> 0;
    const tok = `${x.toString(36)}.${gen}`;
    if (tok !== libToken) { libToken = tok; media.epoch++; }
  },
};

/** Integer with thousands separators. */
export const fmtInt = (n: number) => n.toLocaleString(locale);

const decFmts = new Map<number, Intl.NumberFormat>();
/** Number with exactly `digits` decimals, in the active language. */
export function fmtDec(n: number, digits: number): string {
  let f = decFmts.get(digits);
  if (!f) decFmts.set(digits, (f = new Intl.NumberFormat(locale, { minimumFractionDigits: digits, maximumFractionDigits: digits })));
  return f.format(n);
}

const BYTE_UNITS = ["unit.B", "unit.KB", "unit.MB", "unit.GB", "unit.TB"] as const;
export function formatBytes(n: number): string {
  let i = 0;
  while (n >= 1024 && i < BYTE_UNITS.length - 1) { n /= 1024; i++; }
  return `${fmtDec(n, i ? 1 : 0)}\u00a0${t(BYTE_UNITS[i])}`;
}
/** Geographic coordinates with the language's decimals ("45.46420, 9.19000" / "45,46420; 9,19000"). */
export const fmtCoords = (lat: number, lon: number) =>
  `${fmtDec(lat, 5)}${fmtDec(0.5, 1).includes(",") ? "; " : ", "}${fmtDec(lon, 5)}`;

/**
 * Formatter of an instant in seconds, created on first use (after
 * initLang(), in the active language). taken_at is "naive" local time:
 * pass `timeZone: "UTC"` so it does not shift; without it, local time.
 */
export function lazyDateFmt(opts: Intl.DateTimeFormatOptions): (ts: number) => string {
  let f: Intl.DateTimeFormat | undefined;
  return (ts) => (f ??= new Intl.DateTimeFormat(locale, opts)).format(new Date(ts * 1000));
}
let decFmt: Intl.NumberFormat | undefined;
const cap = (s: string) => s.charAt(0).toLocaleUpperCase(locale) + s.slice(1);
const monthFmt = lazyDateFmt({ month: "long", year: "numeric", timeZone: "UTC" });
const fullFmt = lazyDateFmt({ weekday: "long", day: "numeric", month: "long", year: "numeric", hour: "2-digit", minute: "2-digit", timeZone: "UTC" });
export const fmtMonth = (ts: number) => cap(monthFmt(ts));
export const fmtFull = (ts: number) => cap(fullFmt(ts));
/** Short date and time (e.g. backup list). */
export const fmtShortDate = lazyDateFmt({ dateStyle: "short", timeStyle: "short", timeZone: "UTC" });
/** Date for a text field: "YYYY-MM-DD HH:MM". */
export const fmtInputDate = (ts: number) => new Date(ts * 1000).toISOString().slice(0, 16).replace("T", " ");
/** Parses "YYYY-MM-DD[ HH:MM[:SS]]" as "naive" local time (seconds); `null` if not a valid date. */
export function parseInputDate(v: string): number | null {
  const m = v.trim().match(/^(\d{4})-(\d{1,2})-(\d{1,2})(?:[ T](\d{1,2}):(\d{2})(?::(\d{2}))?)?$/);
  if (!m) return null;
  const [y, mo, d, hh, mi, ss] = [+m[1], +m[2], +m[3], +(m[4] ?? 0), +(m[5] ?? 0), +(m[6] ?? 0)];
  if (y < 1000 || hh > 23 || mi > 59 || ss > 59) return null;
  const ms = Date.UTC(y, mo - 1, d, hh, mi, ss);
  // No April 31 or February 30: the date must stay as written.
  const back = new Date(ms);
  if (back.getUTCFullYear() !== y || back.getUTCMonth() !== mo - 1 || back.getUTCDate() !== d) return null;
  return ms / 1000;
}
/** Shooting data on one line: "ISO 100 · 1/250 s · f/2.8 · 35 mm". */
export function fmtShot(s: ShotInfo): string | null {
  const parts: string[] = [];
  if (s.iso) parts.push(`ISO ${s.iso}`);
  const dec = (decFmt ??= new Intl.NumberFormat(locale, { maximumFractionDigits: 1 }));
  if (s.exposure) parts.push(s.exposure >= 1 ? `${dec.format(s.exposure)} s` : `1/${Math.round(1 / s.exposure)} s`);
  if (s.fnumber) parts.push(`f/${dec.format(s.fnumber)}`);
  if (s.focal) parts.push(`${Math.round(s.focal)} mm`);
  return parts.length ? parts.join(" · ") : null;
}
export function fmtDuration(ms: number): string {
  const s = Math.round(ms / 1000);
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

/**
 * Key for shortcuts: Latin letters by character ("KeyF" even on
 * Dvorak/AZERTY keyboards), the others by position (e.code), so they also
 * work with a Cyrillic layout.
 */
export function keyCode(e: KeyboardEvent): string {
  return /^[a-z]$/i.test(e.key) ? `Key${e.key.toUpperCase()}` : e.code;
}

/** Listens to a payload-less event: `cb` gets no arguments. */
function listenVoid(event: string, cb: () => void): Promise<UnlistenFn> {
  return listen(event, () => cb());
}

/** Small helper to create DOM elements. */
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
  // Accessibility: icon-only buttons and unlabeled fields get a name for
  // screen readers (the tooltip or the placeholder).
  if (!el.hasAttribute("aria-label")) {
    const name = el.getAttribute("title") || ((tag === "input" || tag === "textarea") ? el.getAttribute("placeholder") : null);
    if (name && (tag !== "button" || !el.textContent?.trim())) el.setAttribute("aria-label", name);
  }
  return el;
}

/**
 * List for a message: the first `max` lines and, if there are more,
 * "… and N more" (`total`: real count, if the list is already truncated).
 */
export function fmtList(items: readonly string[], max = 10, total = items.length): { list: string; more: string } {
  return {
    list: items.slice(0, max).join("\n"),
    more: total > max ? `\n${t("common.andMore", { count: total - max })}` : "",
  };
}
