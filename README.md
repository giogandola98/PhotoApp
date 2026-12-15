# PhotoApp

A fast, compact photo library for **macOS, Windows and Linux**, designed as a
replacement for Apple Photos.

## What it does

- **Import** of folders/drives and of the **Apple Photos library** (originals,
  HEIC, videos, Live Photos, RAW+JPEG, edited versions, favorites, hidden
  items, albums and folders, GPS, titles and captions). The Apple Photos
  library is only read, never modified. Repeating the import adds only what is
  missing.
- **Compact, safe storage**: every original is stored only once
  (content deduplication, BLAKE3 hash). When worthwhile it is compressed
  *losslessly*, and the compression is accepted only if decompression gives
  back **exactly the same bytes**. Export returns the identical original.
- **Albums without duplicates**: an album holds only references.
- **Favorites** with one click on the heart of each thumbnail.
- **Recently Deleted**: deleted items are kept for 30 days, then they are
  really deleted and the space is freed (or right away with *Empty Trash*).
  What you delete permanently does not come back with a new import from
  Apple Photos.
- **Integrity check**: re-verifies that every original is still bit-for-bit
  identical to the imported one (*Import* menu), tells damaged files apart
  from unreadable ones (disk, missing file) and saves a full report in
  `logs/`. A damaged original is repaired by re-importing its source.
- **Catalog backup**: automatic on open if the last one is more than
  24 hours old and the catalog has changed since then (3 are kept); safety
  backups before an import, a format upgrade and a restore (the 2 most recent
  of each kind are kept); manual whenever you want (never deleted).
  Before a small import (up to 20 files) the copy is skipped if there is an
  automatic backup from the last 24 hours and the catalog has not changed
  since then. If automatic backups fail and there is no successful one in
  the last 3 days (or there is none at all), the app warns you.
  They contain **only the catalog** (`library.db`: albums, favorites, edits,
  metadata), never the originals or the caches: for the originals you need a
  disk backup (Time Machine, a copy of the `.photoapp` folder). Restoring a
  catalog does not bring back permanently deleted originals.
- **Globe map** with photos grouped by place (MapLibre + OpenFreeMap).
- **Non-destructive editing**: exposure, contrast, highlights/shadows,
  whites/blacks, temperature/tint, saturation, vibrance, vignette,
  rotation. For advanced RAW development the photo opens in **darktable** or
  **RawTherapee** (free), without touching the original.
- **Formats**: JPEG, PNG, TIFF, WebP, GIF, BMP, HEIC/HEIF, AVIF, RAW
  (CR2, CR3, NEF, ARW, DNG, RAF, ORF, RW2, PEF, …), video (MOV, MP4, …).

## The library

It is a self-contained `*.photoapp` folder, which can also be moved to an
external drive:

```
Photos.photoapp/
  library.db            catalog (SQLite)
  originals/ab/<hash>   originals
  cache/                thumbnails and previews (regenerable, can be deleted)
  edits/<id>/           working copies and darktable/RawTherapee edit files
  backups/              catalog-only backups (never originals or caches)
  logs/                 import and verification reports
  library.lock          who has the library open (one app at a time)
```

Up to 0.1.4 the copies for external editors lived in `cache/edit/`:
on open they are moved to `edits/` (the whole cache stays deletable).
The app log (`app.log`, rotates by itself at 1 MB × 3) is in the app's
system log folder.

## Installation (unsigned builds)

Download the package from the *Releases* page.

- **macOS** (11 or later): the app is not signed by Apple. On first launch
  right-click the app → *Open* → *Open*. If macOS says it is "damaged",
  run `xattr -dr com.apple.quarantine /Applications/PhotoApp.app`.
  To import from Apple Photos, grant PhotoApp *Full Disk Access*
  (System Settings → Privacy & Security).
- **Windows**: SmartScreen → *More info* → *Run anyway*.
- **Linux**: `.AppImage`, `.deb` or `.rpm`.

HEIC/HEIF photos open everywhere with the built-in decoder, without external
programs. Video thumbnails (and AVIF photos): on macOS they work out of the
box (system Quick Look and sips); on Windows/Linux `ffmpeg` must be in the
PATH. Playback of HEVC videos (iPhone) depends on the system: on Windows you
need the "HEVC Video Extensions", on Linux the GStreamer plugins.

The map uses online tiles from [OpenFreeMap](https://openfreemap.org): photos
never leave the computer, only the tile requests do.

## Development

Requirements: stable Rust, Node 20+.

```sh
npm install
npm run tauri dev        # app in development mode
cargo test -p photocore  # engine tests
cargo run -p photocore --release --bin photoctl -- Test.photoapp import ~/Pictures
```

To publish a release: `git tag vX.Y.Z && git push --tags` (see
`.github/workflows/release.yml`).
