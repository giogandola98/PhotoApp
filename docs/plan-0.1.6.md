# PhotoApp v0.1.6–0.1.17 — implementation plan

## Sub-releases (decided by the user on 2026-12-13)

The plan no longer ships all at once: each group of phases is its own
release, so it ships sooner. Every sub-release goes through the mandatory
full review (see `CLAUDE.md`) before the tag.

| Release | Content | Phases (section 12) |
|---|---|---|
| 0.1.6 | Catalog v5, native Options menu on all platforms, `JobRegistry`; backup to a folder (external disk, NAS, cloud folder) | 1, 2 |
| 0.1.7 | Fix for the folder backup: a deleted original stays as long as a retained catalog references it (see 2.13) | — |
| 0.1.8 | Remote backup to S3 (AWS, B2, R2, Wasabi, MinIO), encryption on by default, keychain, guided restore, encrypted local folder | 3a |
| 0.1.9 | Fix: menu items that open another menu (e.g. "Add to album" from right-click on the grid) did nothing; keyboard-usable menus; same location for several selected photos (e.g. a burst), brought forward from the multi-photo editing of 0.1.13 | — |
| 0.1.10 | Automatic enhancement ("magic wand") in the editor, for RAW and JPEG: adjustments computed from the photo and editable, also on several selected photos (section 14) | — |
| 0.1.11 | Backup to SFTP | 3b |
| 0.1.12 | Immich: one-off import, continuous sync, Immich as a backup destination (section 13) | 3c |
| 0.1.13 | Editing several photos together with undo; star ratings and keywords (XMP) | 4, 5 |
| 0.1.14 | Smart albums; shared analysis pipeline, duplicates and similar photos; RAW+JPEG pairs shown as one photo (section 5.1) | 6, 7 |
| 0.1.15 | Content search (local CLIP) | 8 |
| 0.1.16 | Direct import from iPhone and cameras | 9 |
| 0.1.17 | Memories and trips; accessibility (section 11) | 10 |

Updated on 2026-12-14 after the plan review (architect, planner,
security-reviewer): the old 0.1.7 is split into S3 (0.1.8) and SFTP (0.1.11),
0.1.7 is the folder backup fix, and the following releases shift by two
positions. FTP/FTPS leaves the plan (possibly later, only FTPS or FTP with
mandatory encryption).

Updated again on 2026-12-14: the user wants **Immich** in all three forms
(one-off import, continuous sync, Immich as a backup destination). It becomes
0.1.12, right after SFTP because it reuses the remote engine, the keychain
and secret handling; the following releases shift by one position.

Updated on 2026-12-14 after publishing 0.1.8: an urgent fix for the context
menu ships as 0.1.9 (versions have three numbers, so no 0.1.8.1); SFTP
becomes 0.1.10 and the following releases shift by one position.

Updated once more on 2026-12-14: the user wants the automatic enhancement
("magic wand") right away. It becomes 0.1.10, after the menu fix; SFTP moves
to 0.1.11, Immich to 0.1.12 and the following releases shift by one position.

The v5 migration ships with 0.1.6 and already contains the columns and tables
of all later releases: it stays frozen, fixes go into a v6.
Device import on Windows (WPD), previously planned for 0.1.7, moves to after
0.1.16.

Plan written with Fable on 2026-12-11 on the v0.1.4 code + v0.1.5 work. Crate
and model sizes are estimates: they must be confirmed in the listed spikes.

## Decisions made

| Question | Decision |
|---|---|
| Release shape | Sub-releases 0.1.6–0.1.17 (see above); each only after the mandatory full review (see `CLAUDE.md`) |
| Backup only while the app is open | Yes, with warnings when the backup is old |
| Verification read-back for SFTP/FTPS | On by default, with the option "trust the transfer (faster)"; plain FTP always read back |
| Device import on Windows (WPD) | Postponed to after 0.1.16. In 0.1.6: volumes with DCIM everywhere, direct iPhone on macOS, gvfs on Linux |
| XMP on export | `dc:subject` = real keywords; albums as `Albums|<name>` behind an option (on for Export library); favorites as 5 stars only if rating is 0 and the option is on |
| Search model | CLIP ViT-B/32 + multilingual text tower (int8 if the spike allows it), on `tract`, with `candle` as fallback |
| Keychain prompts after every update (ad-hoc signing) | Accepted and documented |
| Out of 0.1.6 | Slideshow, video trimming, Apple signing |

## 0. Starting point

- **Catalog** (`crates/photocore/src/db.rs`):
  - `SCHEMA_VERSION = 4`; `MIGRATIONS` is an append-only list, run inside a single `atomic`.
  - Before migrating, the `before-vN` backup is made (`prima-della-vN` up to 0.1.9); afterwards `VACUUM` runs; a catalog newer than the build is rejected.
  - `Db.conn` is private.
- **Library**:
  - one writer and three readers;
  - `store_gate` is an RwLock: import takes it shared, purge exclusive.
- **Blob store**: addressed by BLAKE3 of the original bytes; codec `raw`, `zstd` or `jxl`.
- **Face analysis**: `Library::scan_faces` is the model for background indexing (batches, half the cores, version in `assets.faces_ver`).
- **Model downloads**: `src-tauri/src/faces.rs`, pinned with BLAKE3, today fully in memory with a 64 MB limit.
- **Shell**:
  - `AppState` has one atomic per job;
  - `maintenance()` runs at startup;
  - the native menu is macOS-only and has a single custom item.
- **Frontend**:
  - `main.ts` is large; `importMenu()` mixes import, verification, export, backup and updates;
  - views follow the `People` model;
  - in the grid's 16-byte record, byte 15 and flag bits 4–7 are free.
- **Adjustments**: one JSON string per asset. `set_taken_at` and `set_location` already work on several photos.
- **XMP**: written only on export, never read.
- **CI**: runs `cargo audit`, so every new crate must pass it.

In v0.1.5 `SCHEMA_VERSION` stays 4 (the `damaged` and `pending_deletes` tables are in the base schema): the next migration is v5.

## 1. Cross-cutting decisions

### 1.1 A single v5 migration, frozen, done first
- **`assets`**: new columns `rating`, `phash`, `analysis_ver`, `place_id`, `country`.
- **`albums`**: new column `rules` (NULL = normal album).
- **New tables**: `keywords`, `asset_keywords`, `dup_ignored`, `undo_log`, `memories`, `memory_assets`.
- **Search**: `assets_fts` recreated with the `keywords` column and the new triggers.
- **Indexes**:
  - partial on `rating > 0`;
  - `asset_keywords(keyword_id, asset_id)`;
  - `assets(place_id)`.
- **`meta.library_id`** (UUID): set at open if missing.
- **Rule**: once merged, v5 is never touched again; fixes go into v6. Downgrade uses the `prima-della-v5` backup (named `before-vN` from 0.1.10).

### 1.2 Hook points, so agents do not collide
- **`db.rs`**: `conn` becomes `pub(crate)`; each feature's queries live in their own module (`keywords.rs`, `smart.rs`, `undo.rs`, `dupes.rs`, `memories.rs`).
- **`src-tauri`**:
  - one command module per feature;
  - lines already prepared in `generate_handler!`;
  - `AppState.jobs: JobRegistry` for background jobs: backup, analysis, device import.
- **i18n**: prepared sections with reserved prefixes: `bk.`, `opt.`, `batch.`, `dup.`, `smart.`, `search.`, `kw.`, `dev.`, `mem.`.
- **Frontend**:
  - `View` variants: `smart`, `duplicates`, `memories`, `memory`;
  - a registry of sidebar sections;
  - the generic `menu-action` event.

### 1.3 Rebuildable indexes live outside the catalog
They stay out of catalog backups, are keyed by hash and therefore do not drift after a restore:
- `<library>/backup/state.db`: backup state;
- `<library>/index/search.db`: CLIP vectors.

### 1.4 A single analysis pipeline
`scan_faces` becomes `analysis.rs`: each photo is decoded only once, then the active passes run (faces, pHash, place, CLIP), each with its own version marker.

## 2. Feature 1 — Backup (top priority)

### 2.1 How the destination is organized
**A. Mirror**: unencrypted local folder. The copy is an openable library `<dest>/<Name>.photoapp/` with:
- `originals/`: the stored bytes, identical to the local ones;
- `library.db`: snapshot replaced only at the end of a run;
- `backups/`: dated snapshots;
- `edits/`: only the edited working copies;
- `photoapp-backup.json`: the marker.

Caches, logs and indexes stay out.

**B. Repository**: S3 and encrypted folder (0.1.8), SFTP (0.1.11); FTP and FTPS out of the plan:
- `photoapp-backup.json`: the manifest;
- `blobs/ab/<name>`: the blobs, encrypted if requested;
- `catalog/library-<UTC>.db.zst[.age]`: catalog snapshots;
- `index/<utc>.idx.zst[.age]`: hash, codec, sizes, hash of the uploaded bytes, deletion log.

### 2.2 State and configuration
- **`backup/state.db`** contains the tables `destinations`, `objects` (per-blob state), `runs` and `multipart`. It is a cache of the destination: with "adopt existing backup" it is rebuilt without uploading anything again.
- **Secrets**: only in the system keychain, one entry per destination.
- **The mirror excludes `backup/`**, so a copy opened as a library cannot back itself up.

### 2.3 Engine
New crate `crates/photobackup`, with a synchronous API; S3 and SFTP use tokio internally. Trait `Remote` with `probe`, `stat`, `put_atomic`, `get`, `list`, `delete`, `rename`. Implementations: `fs` and `s3` (0.1.8), `sftp` (0.1.11), plus a fake backend with fault injection for tests.

A backup run:
1. **Destination check**: the marker or manifest must carry the expected destination id and `library_id`. A path that merely exists is never written. If the last writer is not us, stop and ask whether to take over.
2. **Catalog snapshot** with the online backup API and `integrity_check`. If it fails, the run stops.
3. **Immediate upload of the snapshot** with `complete: false`.
4. **Work list**: the snapshot's blobs minus those already `done`, newest first.
5. **For each blob**, with `store_gate` shared only while reading:
   - source check (the BLAKE3 of the decoded bytes must match the name; otherwise it goes into `damaged` and is not uploaded);
   - upload under a temporary name, then atomic rename or PUT;
   - copy check:
     - fs: read back with `F_NOCACHE`;
     - S3: `Content-MD5` plus HEAD;
     - FTP and SFTP: read back;
   - recorded as done only after the check.
6. **Finish**: final snapshot and index, then the manifest with `complete: true` last. In the mirror, `library.db` is replaced only here.
7. **Deletions**: see 2.5.
8. **Catalog snapshot retention**: one per day for 7 days, then one per week for 6 weeks.

Resuming and coexisting with other jobs:
- state is per blob, so the backup resumes where it stopped;
- S3 uses multipart above 16 MiB (one part); resuming parts is postponed;
- FTP and SFTP restart only the current file;
- it works on a snapshot, so it coexists with import, verification and export;
- it stops before a library switch or a restore;
- on app exit it is cancelled without asking for confirmation, because it resumes on its own.

### 2.4 Scheduling and status
- **When it starts**:
  - after `maintenance()`;
  - after every import;
  - every 15 minutes;
  - when the destination becomes reachable again (light check every 60 seconds).
- Destinations are backed up one at a time, with exponential backoff after an error.
- **Per-destination status**: last success, last error, how much is left to copy, "staleness" level (over 7 days warning, over 30 alarm).
- **Where it shows**: in the settings, in a disabled row of the Options menu and in a notice at the bottom of the sidebar.

### 2.5 Propagating deletions
- **Log**: a blob no longer in the catalog gets `missing_since`. After 30 days it is deleted from the destination; if it reappears, the mark is removed. The log is also in the index on the destination.
- **Mass-deletion guard**: if a run would mark more than 5% of the blobs (threshold with a minimum of 5 and a maximum of 500), it marks nothing and asks for explicit confirmation.
- **Never delete** in a run with an unhealthy catalog or damaged originals.

### 2.6 Cloud-synced folders
- **Detection**:
  - **macOS**: `~/Library/CloudStorage/`, `~/Library/Mobile Documents/`, `~/Dropbox`, `~/OneDrive*`, or the `SF_DATALESS` flag;
  - **Windows**: OneDrive, Dropbox, iCloud roots, or `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`/`OFFLINE`;
  - **Linux**: from the folder name.
- There is also a checkbox to turn it on or off by hand.
- **Cloud mode**:
  - each file is read back only once, right after writing it;
  - afterwards it is checked only with `stat`;
  - "Verify backup" is disabled, with an explanation of why;
  - opening the copy directly from there is discouraged.

### 2.7 Encryption
- **On by default** for remote destinations (see 2.13); the encrypted folder always is.
- **`age` format**:
  - one X25519 identity per destination;
  - the identity lives in `keys/identity.age`, protected with scrypt by the password, separate from the manifest;
  - automatic backups do not ask for the password;
  - files can also be opened with `age` or `rage`, without PhotoApp.
- **Object names**: `keyed_blake3(name_key, hash)`, so from outside one cannot tell which photos are there. File sizes stay visible.
- **Setup**:
  - password entered twice;
  - mandatory checkbox "if I lose the password I lose the backup";
  - "Save recovery key…";
  - decryption test before the first upload.
- **An encrypted local folder** uses the repository format, so it is not an openable library.

### 2.8 Restore from backup
- **Wizard steps** (from Options and from the start screen):
  1. choose the destination;
  2. enter password or recovery key;
  3. choose the snapshot;
  4. choose a new, empty folder, with a space check;
  5. the download resumes where it stopped;
  6. full verification;
  7. open and report.
- It never writes into an existing library.
- **If a mirror is opened as a library**, PhotoApp warns and "detaches" it (new `library_id`): from then on the engine no longer writes to it.

### 2.9 Crates
| Purpose | Choice | Notes |
|---|---|---|
| S3 | `rusty-s3` + the existing `reqwest` (rustls) | signing without I/O, multipart, custom endpoints |
| FTP/FTPS | `suppaftp`, synchronous API, rustls | pure Rust |
| SFTP | `russh` + `russh-sftp`, ring backend | pure Rust. Check `rsa` (RUSTSEC-2023-0071) with `cargo audit`; host keys are trusted on first use and a change blocks |
| Keychain | `keyring` v3, native on macOS and Windows, Secret Service on Linux | on Linux without Secret Service the destination is not added (clear error), never a plaintext secret in a file |
| Encryption | `age` | standard, reviewed format |
| Checksum | `md-5` | for `Content-MD5` |

Estimated app size increase: about 5–7 MB. To be measured.

### 2.10 Interface
`src/backup.ts` contains:
- **list of destinations** with their status;
- **wizard**: type, connection (with presets for AWS, B2, Wasabi, R2; MinIO via "other", with path-style addresses), connection test, encryption and options;
- **actions**: back up now, pause, remove (removing a destination never deletes remote data); restore is a separate wizard (0.1.8); "verify backup" postponed;
- **progress** from the `backup-progress` event in the sidebar.

### 2.11 Risks and how they are avoided
- **Corrupt originals**: source check before uploading; blobs are immutable.
- **Cascading deletions**: 30-day wait, mass-deletion guard, integrity check.
- **Wrong disk**: the marker with the ids is required.
- **Two Macs on the same destination**: takeover only when explicit.
- **Partial copies**: temporary names, the manifest as the last step, the `complete` flag.
- **Cloud files downloaded again**: in cloud mode every new file is read back once; files already there are trusted by size.
- **Credentials**: only in the keychain, never in logs.

### 2.12 Tests
- **Fake backend with faults**: interruption and resume at every step, corrupt write, truncated upload, destination that disappears, mass-deletion guard, backoff, adoption, takeover.
- **fs**: the mirror opens and passes `verify_originals`.
- **Real servers in Linux CI**: MinIO, SFTP and FTP in containers.
- **Encryption**: round trip, wrong password, compatibility with the `age` CLI.
- **Restore**: round trip with byte-by-byte comparison, resume after interruption.
- **Cloud mode**: check that it does not open files for reading.
- **`photoctl`**: `backup` and `restore` commands.

Estimate: about 20 days.

### 2.13 Fixes after the plan review (2026-12-14)

They take precedence over sections 2.1–2.12, which were based on the 0.1.4
code.

**Folder backup (0.1.7).** Vanished originals were deleted after 30 days,
but the catalogs retained in `backups/` stay up to 7 weeks: an old catalog
could reference originals already removed from the backup. Now an original is
deleted only after 30 days and only if it vanished before the oldest retained
catalog.

**Engine.**
- Before the backends, the engine is restructured around a `Layout`
  (mirror or repository: names, marker or manifest, finish) and a byte
  transform (none, zstd, age). Plaintext hash and hash of the sent bytes stay
  distinct. The mirror tests must not change.
- `Remote::put` receives a source of known length that can be reopened, to
  retry a PUT or a part and to compute `Content-MD5` before sending.
- Verification declared by the backend: on S3 `Content-MD5` for PUT and parts
  plus `HEAD` (size and ETag computed locally), without downloading again;
  full read-back only in "Verify backup" and in restore.
- The repository manifest has its own name (`photoapp-repository.json`),
  distinct from the mirror marker.
- Everything written to the destination is immutable: blobs, catalogs,
  indexes and numbered manifests (`manifest/<seq>.json`, highest wins;
  `If-None-Match: *` where the service supports it: to do).
- `state.db` moves to v2 with step migrations (`user_version`): `multipart`
  table, keychain reference, pinned public key.
- `photobackup` uses blocking `reqwest` or a private runtime, never inside an
  async Tauri command.

**Security.**
- *Authenticity*: age public key, `name_key` and KDF parameters are pinned
  locally at setup and are not reread from the remote manifest; a change
  blocks the backup. Manifest and indexes are authenticated (MAC with a key
  derived from the identity) and numbered, so a rollback is noticed.
  scrypt parameters below a minimum threshold are rejected.
- *Encryption*: on by default for remote destinations, can be turned off only
  by an explicit choice. Automatic runs encrypt with the public key alone; the
  password is needed only for restore and full verification.
  Recovery key = full age identity, saved to a file and read back as a check
  (re-entering it for confirmation: to do).
  Identity also protected in `keys/identity.age`, separate from the manifest.
- *Restore from a hostile destination*: catalog opened read-only with
  `trusted_schema=OFF`, `integrity_check` and expected schema (no unknown
  triggers, views or virtual tables); names only `[0-9a-f]{64}`; caps on the
  decompressed size and comparison with the index; BLAKE3 of every blob.
  Restore always copies into a new folder, even from the mirror.
- *Compromised destination*: detect versioning or Object Lock on the bucket
  and warn if missing; document an IAM policy without `DeleteObject`;
  never overwrite an existing object.
- *Secrets*: they only go from the interface to Rust and never come back
  (`has_secret` in reads not done yet); types that do not print and are
  zeroized; errors scrubbed of signed URLs, credentials and query strings
  before `last_error` and logs, with a dedicated test. No redirects to
  custom endpoints.
- *Linux without Secret Service*: the destination is not added, with a clear
  error; never a plaintext file.
- *SFTP (0.1.11)*: server key fingerprint shown and confirmed on first
  connection, a change blocks; exception for RUSTSEC-2023-0071 justified in
  `cargo audit`, or `russh` without RSA.

**Postponed.** Multipart resume of encrypted files (for now the file
restarts), automatic index compaction, scheduled sample read-back.

**Postponed from the 0.1.8 review** (medium or low risk, to do in upcoming
sub-releases):
- adopting encrypted objects after lost state: compare them with the
  authenticated index instead of trusting the size;
- unreadable latest manifest: fall back to the latest valid one;
- fingerprint of `keys/identity.age` in the local configuration and in the
  manifest, checked every day;
- multipart uploads left half-done after a crash: abort them at the start of
  the run;
- keychain: account with an installation identifier (duplicated libraries
  share destination ids);
- a library with an unfinished restore (`.photoapp-restore/`) is refused or
  flagged at open;
- "protected bucket" text: Object Lock without default retention does not
  protect; also check retention;
- warning if the recovery key is saved in a synced folder or in the
  destination itself;
- performance: parallel uploads, batched fsyncs, streaming index.

## 3. Feature 2 — Options menu
- **Native menu** on all platforms:
  - macOS: the current structure plus Options;
  - Windows and Linux: File, Options, Help.
- **Options items**:
  - Verify library…
  - Catalog backup…
  - Export library…
  - Find unlinked originals…
  - separator
  - Backup…
  - Back up now
  - status row, disabled
  - Restore from backup…
- **Other locations**:
  - "Check for updates…" goes in the app menu on macOS and in Help elsewhere;
  - Export library leaves File.
- **Events**: every item emits `menu-action` with its id.
- **Custom Undo/Redo**, for feature 3. Text fields use the webview's undo.
- **Import button**: only "Folder or disk…", "Apple Photos library…" and devices remain.
- **Tests**: every menu id has a handler in the frontend.

Estimate: 3 days, including the hook points and v5.

## 4. Feature 3 — Editing several photos together (like Lightroom)
- **Schema**: `undo_log`, with zstd-compressed JSON payload; the last 30 are kept.
- **`apply_adjustments(ids, source_json, groups)`**: merge at JSON value level, unknown keys are kept. Groups:
  - Light
  - White balance
  - Color
  - Effects
  - Rotate/flip
  - Straighten
  - Crop
- **Rotation**: `rotate(ids, ±90)`, with the same crop math as the viewer, moved into a single tested Rust function.
- **Date, time and location**: use the existing functions (the same location for several photos already exists since 0.1.9, from the right-click menu).
- **Transactions**: each operation is in a transaction with its undo entry.
- **Videos**: excluded and counted in the result.
- **Undo and redo**: restore only where the current value is still the recorded one.
- **Frontend**:
  - copy adjustments with Cmd/Ctrl+Shift+C;
  - "Paste…" with a checkbox per group (geometry unchecked by default);
  - "Sync from this photo";
  - rotating several photos together;
  - "Undo <operation>" in the Edit menu and a toast with Undo;
  - confirmation above 50 photos.

Estimate: 5 days.

## 5. Feature 4 — Duplicates and similar photos
- **pHash** (DCT 32×32) and dHash written by us, computed on the unedited decode. Search is banded, followed by the exact Hamming distance.
- **Categories**:
  - "Same photo, different file": Hamming ≤ 4 and same aspect ratio;
  - "Bursts and near-identical": same camera, a few seconds apart, Hamming ≤ 12, or CLIP cosine ≥ 0.93.
- **Excluded**: RAW+JPEG pairs and Live Photo components.
- **Which to keep, suggested**:
  - highest resolution;
  - then the one with edits, stars, favorite or albums;
  - then the largest file;
  - then the one imported first.
- **`resolve`**: merges albums, keywords, favorite and stars into the kept photo, then sends the others **to the trash**. Never direct deletion.
- **Interface**:
  - groups side by side with the photo to keep selectable;
  - "Keep all";
  - the space that will be freed;
  - "accept suggestions" only for the safest category.

Estimate: 5 days, plus 2 for the shared pipeline.

### 5.1 RAW+JPEG pairs (decided by the user on 2026-12-15)
- **Detection**: same source folder, same file name without extension
  (`IMG_1234.CR2` + `IMG_1234.JPG`), same EXIF capture time to the second and
  same camera (make, model, serial when present). Apple Photos pairs (`_4`
  RAW next to the JPEG original) count too. Run at import and once on
  existing libraries.
- **Shown as one photo**: the grid shows the RAW; the JPEG is linked to it
  (catalog column `pair_of`), never deleted.
- **In the viewer**: a button switches the preview between RAW and JPEG.
- **At import**: option "Don't import the JPEG of RAW+JPEG pairs". Off by
  default (the JPEG is the camera's rendering, someone may want it); when
  on, the import log lists the skipped JPEGs.
- **Export, backup, trash, albums**: the pair moves together; export follows
  the chosen version (RAW original, JPEG, or both).
- Excluded from duplicate detection (above).
- Estimate: 2 days.

## 6. Feature 5 — Smart albums
- **Schema**: `albums.rules` as JSON `{match: all|any, rules: [...]}`, with one level of nested groups.
- **Rule fields**:
  - dates, also relative;
  - favorite, kind;
  - camera, lens;
  - person, place (box on the map, then city and country);
  - stars, keywords;
  - edited, duration, has location, file type;
  - ISO, aperture, focal length;
  - text;
  - album membership, import date.
- **Compiler to `WHERE`** with bound parameters only. An unknown field gives an empty result with a warning.
- **Interface**:
  - rule editor with a live count;
  - its own icon;
  - no dropping onto it;
  - "Convert to normal album".

Estimate: 4 days.

## 7. Feature 6 — Content search (local)
- **2-day spike** to choose the model. Preferred candidate: CLIP ViT-B/32 + `clip-ViT-B-32-multilingual-v1` (MIT + Apache-2.0, about 225 MB in int8). Alternatives: SigLIP 2 or OpenCLIP XLM-R. To be confirmed:
  - that it runs in tract;
  - quality in the 8 languages;
  - speed;
  - the loss with int8.
- **Generalized download** in `src-tauri/src/models.rs`:
  - streams to disk with resume;
  - BLAKE3 check;
  - downloads from the project's release, with Hugging Face as fallback.
- **Index** in `index/search.db`: about 51 MB per 100,000 photos in int8. Not included in backups.
- **Indexing**: a pass of the shared pipeline, newest photos first, pausable.
- **Search**: brute-force comparison in memory, in a few milliseconds. "Find similar" comes for free.
- **Interface**: metadata results first, then the "By content" section.

Estimate: 8 days plus the spike.

## 8. Feature 7 — Star ratings and keywords
- **Schema**:
  - `assets.rating` from 0 to 5;
  - `keywords` as a tree;
  - `asset_keywords`;
  - FTS column.
- **Management**: create, edit, merge and rename; suggestions while typing; add and remove on several photos (with undo).
- **XMP reading** with `quick-xml`:
  - `name.xmp` and `name.ext.xmp` files next to the photo;
  - if there is time, also XMP embedded in the file;
  - fields `xmp:Rating`, `dc:subject`, `lr:hierarchicalSubject`, `dc:title`, `dc:description`;
  - a broken XMP never makes the import fail.
- **Apple Photos**: keywords come from `ZKEYWORD` and the join table, with columns found via `pragma_table_info`. Re-importing only adds.
- **XMP writing on export**: rating, flat `dc:subject`, `lr:hierarchicalSubject`. Originals are never touched.
- **Interface**:
  - stars in the Info panel and in the grid (byte 15 of the record);
  - keys 0 to 5;
  - keywords with suggestions;
  - keyword manager;
  - filters.

Estimate: 5 days.

## 9. Feature 8 — Direct import from iPhone and cameras
- **Everywhere**: volumes with a DCIM folder appear in the Import menu.
- **macOS**:
  - **How**: ImageCaptureCore via `objc2-image-capture-core`; HEIC/HEVC originals not converted; Live Photos paired; `IMG_E` as the edited version; `.AAE` ignored; ProRAW kept exact.
  - **Already imported photos**: skipped without downloading them, via `source_map` with `device:<id>` and `path|size|date`.
  - **Flow**: list, selection, staging on the library volume, `import_items`, staging cleanup.
  - **Limits**: no "delete from device"; photos that are only on iCloud are not reachable, and the user must be told.
- **Linux**: gvfs mounts (`gphoto2:`, `mtp:`, `afc:`), no guarantees.
- **Windows WPD**: after 0.1.16.
- **Files**: `src-tauri/src/devices/`, `src/devices.ts`.

Estimate: 7.5 days.

## 10. Feature 9 — Memories and trips
- **Schema**:
  - `assets.place_id`, `assets.country`;
  - `memories`, keyed by start day and place, so user edits survive;
  - `memory_assets`.
- **Offline gazetteer**:
  - from GeoNames `cities15000`, with names in the 8 languages, about 2 MB;
  - CC BY 4.0 license: must be credited in About and in the README;
  - also serves place search and the "place" rule of smart albums.
- **Algorithm**:
  - **Home**: the dominant area per year.
  - **Trip**: consecutive days more than about 75 km from home; photos without GPS from those days are added.
  - **Event**: a dense cluster of photos at home.
  - Updates are incremental after every import.
- **Titles**: "Place, date range" with `Intl.DateTimeFormat.formatRange`.
- **Cover**: the best photo, which the user can change.
- **Interface**: tabs per year; rename, change cover, hide. No slideshow.

Estimate: 6 days.

## 11. Accessibility — larger work

In the review before 0.1.5 the quick items were fixed (labels, `aria-pressed`, `aria-current`, progress bars, viewer as a modal dialog, contrast). Remaining, to do in 0.1.6:
- **Grid**: `listbox`/`grid` semantics with `aria-selected`, active element with `aria-activedescendant` (the grid is virtualized: off-screen cells do not exist), announcement of position and total.
- **Context and theme menus**: done in 0.1.9: `menu`/`menuitem` roles, arrows, Home/End, Esc and Tab, focus that enters the menu and returns where it was. Remaining: opening from the keyboard (Shift+F10, Menu key, with the menu on the focused cell), `menuitemradio` for the theme, accessible name of the menu and `aria-haspopup` on items that open another menu.
- **Picking a location on the map**: chosen coordinates announced (live region), latitude/longitude fields or "use map center" as a keyboard alternative to clicking, maplibre control texts translated.
- **Keyboard cropping**: box and handles movable with arrows (Shift for large steps), aspect ratio locked as with the mouse, values announced.
- **Map**: markers reachable with Tab and activatable with Enter, with a name (place and number of photos); list alternative for those who do not use the map.
- **Zoomed viewer**: with zoom active, arrows pan the photo (Shift for large steps) instead of doing nothing.
- **Single-key shortcuts** (F, I, E, Del…): limited to the viewer and the grid when focused, never while another control has focus; an option to turn them off (WCAG 2.1.4).

Estimate: 4 days.

## 12. Phases

| Phase | Content | Depends on | Days |
|---|---|---|---|
| 1 | Options menu, hook points, v5, `JobRegistry`, `menu-action` | v0.1.5 | 3 |
| 2 | Backup: engine, mirror, cloud folders, scheduling, status, deletion wait, `photoctl backup` | 1 | 7 |
| 3a | Backup: engine restructuring, S3, encryption, keychain, restore, encrypted folder | 2 | 16 |
| 3b | Backup to SFTP | 3a | 3 |
| 3c | Immich: import, sync, destination | 3a | 9 |
| 4 | Editing several photos and undo | 1 | 5 |
| 5 | Star ratings and keywords | 1 | 5 |
| 6 | Smart albums | 1 (and 5 for stars and keywords) | 4 |
| 7 | Analysis pipeline, pHash, duplicates | 1 | 7 |
| 8 | Content search | 7 | 10 |
| 9 | Device import | 1 | 7.5 |
| 10 | Memories and gazetteer | 1 | 6 |

### Parallel work after phase 1, separate files
- **B — Backup** (phases 2–3): `crates/photobackup/**`, `src-tauri/src/backup.rs`, `src/backup.ts`.
- **I — Immich** (3c, after 3a): `crates/photoimmich/**`, `src-tauri/src/immich.rs`, `src/immich.ts`; the destination part is a `photobackup` backend.
- **M — Metadata** (4 → 5 → 6): `photocore/src/{batch,undo,keywords,xmp,smart}.rs`, `export.rs`, `applephotos.rs`, `import.rs` (XMP files next to the photos), `src/{batch,keywords,smart}.ts`, `viewer.ts`, `grid.ts`.
- **A — Analysis** (7 → 8): `photocore/src/{analysis,dupes,clip}.rs`, `faces.rs`, the scanning part of `library.rs`, `src-tauri/src/{faces,models,analysis}.rs`, `src/{duplicates,search}.ts`.
- **D — Devices** (9): `src-tauri/src/devices/**`, `src/devices.ts`.
- **T — Trips** (10): `photocore/src/{memories,places}.rs`, gazetteer, `src/memories.ts`.

Rules between work streams:
- **M and D** both touch `import.rs`: M changes `ImportItem` first.
- **A** owns search (`search.ts`, `Db::search`).
- **Shared files** (`main.ts`, `lib.rs`, `i18n.rs`, `locales`): each edits only its own prepared section.
- **Testing**: only on copies of test libraries. Development builds migrate to v5.

Before publishing: full review with all agents (see `CLAUDE.md`).

## 13. Feature 10 — Immich (0.1.12)

The user has an Immich server and wants all three forms together. Only
Immich's public API is used (API key, never the account password) and the
server version is checked (`GET /api/server/version`): below the minimum
supported version it stops with a clear message, because the API changes
between versions.

**Connection (shared by the three forms).**
- Server address and API key; the key lives only in the keychain, like
  destination secrets (section 2.13), and never goes back to the interface.
- HTTPS by default. HTTP only for local network addresses and with an
  explicit choice; self-signed certificate accepted only by pinning its
  fingerprint (a change blocks, as for SFTP).
- No redirects to another host; errors scrubbed of key and query string
  before logging.
- Minimum API key permissions documented for each form (read for import,
  upload for the destination).

**1. One-off import** (Import menu → "From Immich…").
- Paged listing with `POST /api/search/metadata`; choice of everything, one
  or more albums, or a date range.
- Downloads the originals (`GET /api/assets/{id}/original`), never the
  re-encoded versions; Live Photos recombined from `livePhotoVideoId`.
- Immich metadata carried into the catalog: favorites, description, edited
  date and location, albums (created if missing). Archived → hidden.
- Every photo goes through `import_items` like a folder import: staging on
  the library volume, delta check, temporary catalog backup.
- Duplicates skipped without downloading them: `source_map` with
  `immich:<server id>:<asset id>` and comparison with the SHA-1 that Immich
  stores for each asset.

**2. Continuous sync** (Immich → PhotoApp).
- Photos uploaded to Immich (for example from the phone app) arrive in
  PhotoApp on their own: incremental run with `updatedAfter` at startup, every
  15 minutes and when the server becomes reachable again, with the same
  scheduler as the backup.
- Chosen albums or the whole library; metadata changes made on Immich apply
  only if that field was not touched in PhotoApp after the last run
  (otherwise PhotoApp wins, without asking).
- **Deletions on Immich never delete anything in PhotoApp**: at most a list
  "deleted on Immich" to review by hand, which moves to the trash only on
  confirmation. Originals are never touched.
- State (last `updatedAt` seen, assets already imported) in an
  `immich/state.db` separate from the catalog, like `backup/state.db`:
  rebuildable, no catalog migration (v5 stays frozen).

**3. Immich as a destination** (PhotoApp → Immich).
- New backup backend, but with its own layout: Immich is a library, not a
  blob archive, so no encryption and no full catalog restore. This must be
  stated clearly in the wizard: it is a browsable copy, it does not replace
  the folder or S3 backup.
- Upload of originals (`POST /api/assets`) with the library's fixed
  `deviceId` and `deviceAssetId` = BLAKE3 hash of the blob; first
  `POST /api/assets/bulk-upload-check` with the SHA-1s to skip what Immich
  already has (even if it came from the phone).
- Verification: the SHA-1 returned by Immich must match the local one.
- Metadata (date, location, description, favorite) with
  `PUT /api/assets/{id}`; albums created and updated; optional: also the
  edited versions as JPEG in a "PhotoApp – modificate" album.
- Deletions: same rules as section 2.5 (30 days, mass-deletion guard) and
  only into Immich's trash, never permanent. Only assets uploaded by
  PhotoApp (our `deviceId`) are deleted.

**Loop between sync and destination.** With both active a photo must not
bounce back and forth: what arrives from Immich already has its `immich:`
entry in `source_map` and is not uploaded again; what PhotoApp uploads has our
`deviceId` and the sync skips it.

**Tests.** Immich server in a container in Linux CI (official docker compose,
pinned version): import, incremental runs, resume after interruption,
deletions not propagated, loop avoided, API key never in logs. Fake server
for error cases (version too old, 401, redirect, changed TLS).

**Crate.** New `crates/photoimmich` with an HTTP client on `reqwest`
(already present), hand-written API types for only the part used.

Estimate: 9 days.

## 14. Feature 11 — Automatic enhancement, "magic wand" (0.1.10)

Done in 0.1.10. Adjustments are computed from the photo and land in the
editor's normal sliders, so they stay editable and non-destructive;
originals are never touched.

- **Computation** (`photocore::auto`): statistics on about 120,000 points of
  the base image (the base thumbnail if present, otherwise the same image the
  editor starts from, downscaled), measured with the same formula as the
  sliders (`edits::pixel`, identical to the WebGL shader). Only the part that
  remains after rotation, straightening and cropping is measured.
- **White balance**: cast measured only on points that are already nearly
  gray as they are (channels within 30% in linear); without enough such
  points (lawn, foliage, sea, sunsets) nothing is corrected. So only a slight
  cast is corrected, and only partly: strong colored light is intentional and
  stays.
- **Exposure**: changes only if the median is outside 0.36–0.6 (below, it is
  brought to 0.45; above, it is darkened down to 0.6), with a limit so as not
  to clip highlights; ±2 stops at most. Then highlights, shadows, whites,
  blacks, contrast and vibrance from percentiles and spread, with
  conservative limits.
- **In the editor**: button at the top of the panel; a second click returns to
  the previous values.
- **On several photos** (right-click on the selection): background job with
  progress and Stop; for each photo, light and color replace the saved ones,
  crop, rotation and the rest stay. Videos and items in the trash are skipped;
  unreadable saved adjustments are not overwritten. The write is conditional
  on the adjustments version (`adj_ver`): if the editor saves in the meantime,
  the computation is redone with the new ones.
- Tested on real photos not belonging to the user (macOS wallpapers, also
  darkened or with a blue cast) before the release.
