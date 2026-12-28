# Changelog

All notable changes to comruvi (ComfyUI Rust Viewer) are documented here.

## Unreleased

## 0.1.7-beta — 2026-12-28

### Added

- The thumbnail grid supports Ctrl/Shift range and toggle selection and Ctrl+A.
  Filtering keeps visible selections and excludes hidden files from drags.
- On Windows, drag one or more original images directly into Explorer or other
  apps without holding Shift. Explorer negotiates copy or move; Filmstrip and
  the viewer also offer a **Drag file** handle for the current image.

### Fixed

- Translators now use their configured PNG text chunk for node matching and field
  extraction. Older metadata indexes are rebuilt as folders are opened, without
  losing saved display rotations.
- Settings are parsed as TOML and replaced only after a complete save. An unreadable
  or invalid configuration is left untouched.

### Changed

- Superseded previews skip remaining pixel processing after the current decode stage.
  Rotating an image regenerates its thumbnail in the background, including during
  a bulk thumbnail rebuild.
- **Full meta** parses embedded JSON when loading the selected image, not on every frame.

## 0.1.6-beta — 2026-12-22

### Fixed

- Metadata indexing reports failed or unfinished files instead of immediately
  retrying persistent errors.
- Folder changes are applied after background jobs finish. Replacing an image
  in place refreshes its preview, thumbnail, and metadata.
- Rotating an image no longer removes raw text from search or marks an
  unindexed file as indexed.
- Filtering keeps the selection, preview, and Info pane in sync. The Info pane
  refreshes when indexing finishes, and Copy workflow works on cached PNGs.
- PNG loading now reads uncompressed international text (`iTXt`), including
  embedded prompts and workflows. Use **Recreate → Metadata** to update existing
  search indexes for affected images.
- Regional prompts with non-ASCII text before an inline LoRA tag no longer panic.

### Changed

- The thumbnail grid and filmstrip draw only visible items. Cached thumbnails
  load in the background, and the app limits how many thumbnail textures it retains.
- Folder scans, preview decoding, and selection metadata load in the background.
  Text filters wait for a pause in typing and discard superseded results.
- PNG metadata extraction skips pixel data instead of reading the entire image.
- Metadata tests now generate their own PNG, EXIF, and XMP fixtures. An opt-in
  [release baseline](docs/performance.md) measures browsing components.

## 0.1.5-beta — 2026-12-21

### Fixed

- Left sidepanel width fix: Folders panel can shrink again when the current
  directory has very long names — panel width is locked like the Info column,
  and tree/favorite labels truncate instead of forcing the min width via
  `TextWrapMode::Extend`.

### Changed

- Config writes `version = 0.15`.


## 0.1.4-beta — 2026-11-18

### Fixed

- Windows MSI no longer asks to “Accept” twice: the beta warning is Next/Cancel;
  only the AGPL page is the license acceptance.
- About / installer binaries now pick up `VERSION` correctly: pack scripts use
  `CARGO_TARGET_DIR` (not a stale repo `target\`), assert ProductVersion, and
  PE resources are stamped from the VERSION file.

## 0.1.3-beta — 2026-11-18

### Fixed

- Deep album trees on network shares no longer freeze the UI on folder switch:
  folder listings use `DirEntry::file_type()` (no per-file `is_dir` stat), the
  tree cache is kept across navigation, missing thumb/meta checks run off the
  UI thread, and central thumb paths reuse scan-time mtime/size.

## 0.1.2-beta — 2026-11-08

Test build for **extended JPEG metadata** (XMP/EXIF in Full meta + broader
`search_blob`). Replaces the mistaken `0.1.1a` tag that shared package version
`0.1.1`. **May be rolled back** if collection or DB growth slows the tool too
much.

### Added

- Toolbar **Full meta** panel (off by default): splits the right Info column and
  shows raw embedded metadata — EXIF, JPEG XMP, PNG text chunks — for writing
  translators.
- JPEG **XMP** extraction (embedded APP1 + optional `.jpg.xmp` sidecar): every
  flattened property is listed in Full meta and usable in translators via
  `xmp = "…"` (any namespace — Digikam, Lightroom, `dc:`, `xmp:`, …).
- Broader EXIF dump in Full meta (all readable tags + `XPKeywords` aliases).
- Volltext search indexes raw EXIF/XMP/PNG text as well as translator fields
  (metadata cache v4).
- Example `digikam.toml` translator showing how to bind Digikam’s XMP keys.

### Fixed

- Metadata cache rebuild no longer fully decodes every image (header-only size)
  or slurps entire JPEGs for XMP (streams APP1 until SOS) — restores responsive
  updates and allows closing while jobs run.
- UI no longer freezes during thumb/meta jobs: thumbnail creation stopped writing
  the metadata DB on every file (which also marked empty caches as fresh),
  thumbnails and metadata jobs no longer run in parallel, selection uses the
  cache instead of re-parsing, and full-image decode is deferred until
  Filmstrip/viewer need it.
- Camera JPEG thumbnails use the embedded Exif preview (fallback: fast
  `thumbnail()`), not a full-resolution Lanczos decode — large `IMG_*.JPG`
  files no longer stall the “creating thumbnails” job.

## 0.1.1-beta — 2026-11-07

### Added

- Config `metadata = "files" | "db"` chooses sidecar JSON vs a central SQLite store;
  `metadata_db` sets the database path (Windows default
  `%LOCALAPPDATA%\comruvi\metadata.sqlite`).
- SQLite rows are keyed by SHA-256 of file name + mtime + size (no folder path), so
  moving images between folders keeps cached metadata and filters stay fast on large
  libraries.
- Config `thumbnails = "distributed" | "central"` with `thumbnail_folder` (default
  `%LOCALAPPDATA%\comruvi\thumbnails\`). Central thumbs use the same content id in a
  two-level hash tree (`aa/bb/<id>.png`).
- **Config** toolbar dialog to switch metadata/thumbnail backends and edit paths.
- Project skill `.cursor/skills/version-release` for compile, MSI, docs, version bump,
  git, and GitHub Release.
- `k2regional` translator for Krea2 Regional Builder workflows.

### Changed

- Default config (fresh install / app defaults) uses `metadata = "db"` and
  `thumbnails = "central"` under `%LOCALAPPDATA%\comruvi\`.
- Config writes `version = 0.11`.

## 0.1.0-beta — 2026-11-01

First beta release (package version `0.1.0`).

### Added

- JPG EXIF Orientation drives display and thumbnail creation (portrait/landscape).
- `.metadata` sidecars store `orientation` (0–3, 90° CW steps from raw pixels);
  cache format version is 3.
- Keys **3** / **2** in Filmstrip and the fullscreen viewer rotate the selection
  90° clockwise / counterclockwise without rewriting the original file; the
  sidecar and thumbnail are updated to match.

### Changed

- Config writes `version = 0.10`.
- Installer warning dialog wording updated from early-alpha to beta.

## 0.091-alpha — 2026-10-29

### Added

- Separate viewer window title shows the current image file name.

### Fixed

- Camera EXIF display: aperture as `f/5.6`, shutter as `1/400`, focal length as
  `200 mm` (Canon/Samsung and other phones no longer show raw fractions like
  `28/5` or `77339/100000000`).

### Changed

- Config writes `version = 0.091`.

## 0.09-alpha (Alpha 9) — 2026-10-28

### Added

- Per-LoRA **Filter** button next to each active LoRA in the info pane; filters the
  folder to images where that LoRA is active (combinable with full text).

### Changed

- Config writes `version = 0.09`.

### Fixed

- Switching folders while thumbnail/metadata background jobs were running could
  leave the image list empty until restart; jobs are cancelled on folder change,
  and folder-watch refreshes are suppressed while workers run.

## 0.08-alpha (Alpha 8) — 2026-10-28

### Added

- Background `.metadata/<filename>.json` sidecars (same lifecycle as thumbnails):
  auto-fill for missing/stale entries, toolbar progress, and **Recreate → Metadata**.
- Toolbar **Recreate** menu replaces the old “Recreate thumbnails” button
  (options: Thumbnails, Metadata).
- Toolbar **Filter** menu: **reset**, **full text** phrase search (case-insensitive,
  contiguous match including spaces) against `.metadata` sidecars; button highlights
  like Thumbnails/Filmstrip while a filter is active.

### Changed

- Config writes `version = 0.08`.

## 0.07-alpha (Alpha 7) — 2026-10-28

### Added

- Open via file association / CLI path: show the image's folder in Thumbnails,
  open the image in the separate viewer; if comruvi is already running, hand the
  path to that instance (single-instance).
- `comruvi.ico` embedded in the PE (and Start Menu shortcuts) so pinning to the
  taskbar shows the comruvi icon.
- Repo-root `VERSION` file as single source of truth (About, config.toml,
  MSI/zip); `build.rs` syncs `Cargo.toml`.

### Changed

- Config writes `version = 0.07`.

## 0.06-alpha (Alpha 6) — 2026-10-28

### Added

- Windows MSI installer warning dialog (Accept / Decline) for early-alpha
  disclaimer with app icon and a link to the GitHub repository.
- First published Windows MSI release artifact.

### Changed

- Windows release binary uses the GUI subsystem so no console window appears
  when launching `comruvi.exe`.
- Config writes `version = 0.06`.
- README: **How to Install** (Windows MSI; macOS/Linux via `cargo run --release`).

## 0.05-alpha (Alpha 5) — 2026-10-21

### Added

- **Shift+drag** a thumbnail, filmstrip image, or viewer image into an open
  ComfyUI browser window to open a new tab with the embedded workflow (same as
  dropping from Explorer/Digikam).
- **Home** / **End** jump to the first or last image in Thumbnails and Filmstrip.
- The current folder is watched so new or removed images update the view while
  comruvi is running (`.thumbnails` writes are ignored).
- Application window/taskbar icon from `cv-ivon.svg`.
- Windows install packages: MSI (`installer/build-msi.ps1` →
  `dist/comruvi-<version>-windows-x64.msi`) and zip/script
  (`installer/pack-windows.ps1`), installing the binary under
  `%LOCALAPPDATA%\comruvi\` and default config/parsers under
  `%USERPROFILE%\.config\comruvi\` with Overwrite/Keep conflict handling.

### Changed

- Project license set to **AGPL-3.0** (`LICENSE`, `Cargo.toml`, README).
- README includes an application screenshot and notes successful builds on
  **Fedora Linux 44** as well as Windows.
- Config writes `version = 0.05`.
- Folder tree and toolbar use painted vector icons (chevrons, up arrow, refresh,
  folder, …) so controls stay readable without relying on Unicode font glyphs.

### Fixed

- Thumbnail view no longer keeps snapping the scroll position back to the
  selected image while using the mouse wheel; only arrow / Home / End keys
  scroll the selection into view.

## 0.04-alpha (Alpha 4) — 2026-10-19

### Fixed

- Folder tree: selecting a folder is separate from expand/collapse, so after
  **↑ Up** you can click back into a subfolder. Ancestors of the current folder
  stay open.
- Folder tree mouse-wheel scroll no longer steals events for the favorites list;
  the tree has its own scroll region and an always-visible scrollbar.
- Thumbnail creation stays responsive: at most a few thumb→texture loads run per
  frame (creation itself was already on a worker thread).
- JPEG **EXIF Orientation** is applied in filmstrip, full viewer, and new
  thumbnails so portrait photos are not shown as landscape. Use
  **↻ Recreate thumbnails** once for older thumbnail caches.

### Changed

- Config writes `version = 0.04`.

## 0.03-alpha (Alpha 3) — 2026-10-19

### Added

- Modular, human-readable **metadata translator** files (TOML) that decide how
  the right-hand info pane is filled. Each file has a trigger and a display-field
  list.
- Default translators shipped in `parsers/` and installed on first run into
  `~/.config/comruvi/parsers` (overridable via `parserdir` in config.toml):
  - `krea-ai` — Krea2 rebalance workflows (Power Lora / LoraManager)
  - `anima-ai` — Positive/Negative CLIP title workflows
  - `z-image` — Z-Image emoji prompt titles + Power Lora
  - `flux2` — rgthree Lora Loader Stack workflows
  - `comfyui-generic` — fallback ComfyUI prompt graph
  - `photo` — JPEG EXIF camera metadata
- JPEG EXIF extraction (camera, lens, shutter, aperture, ISO, focal length, date).
- Info pane shows which translator matched (`Parser: …`).

### Changed

- Right-pane fields are no longer hardcoded in Rust; they come from the matched
  translator, in file order.
- Config writes `version = 0.03` and `parserdir`.
- Generic ComfyUI fallback no longer shows a redundant `Generator: ComfyUI` row
  (`Type` already identifies the image).

### Documentation

- Parser/translator TOML syntax is documented in [parsers/README.md](parsers/README.md).

### Known limitations

- Compressed PNG `zTXt` / `iTXt` is not yet parsed.
- An abandoned thumbnail worker may finish the image it was already processing
  before it exits.

## 0.02-alpha (Alpha 2) — 2026-10-17

### Fixed

- Switching folders while thumbnails are generating now abandons the previous
  job and starts one for the new folder, so intermediate folders are not left
  without an indicator or generation pass.
- LoRA extraction now reads rgthree **Power Lora Loader** slots (`lora_1`,
  `lora_2`, … with on/strength), so Krea2-style workflows show their LoRAs.

### Known limitations

- JPEG EXIF/XMP and compressed PNG `zTXt` metadata are not yet parsed.
- An abandoned thumbnail worker may finish the image it was already processing
  before it exits.

## 0.01-alpha (Alpha 1) — 2026-10-17

### Added

- Initial Rust/egui image viewer for PNG, JPG, and JPEG.
- Folder tree, thumbnail grid, filmstrip, and synchronized secondary viewer.
- Compatible `.thumbnails/<original filename>.png` thumbnail storage.
- Background thumbnail creation with a progress indicator.
- Persistent TOML configuration at `~/.config/comruvi/config.toml`, including
  last folder, up to ten favorite locations, and future-facing display settings.
- ComfyUI PNG `prompt`/`workflow` metadata extraction, field copy controls, raw
  workflow copy, model details, and sampling parameters.
- Standard and LoraManager LoRA extraction, with inactive LoRAs shown in gray.
- Independent zoom/pan controls in filmstrip and secondary viewer: wheel or
  Up/Down to zoom, drag to pan, `0` to fit, and `1` for 100% zoom.
- Filmstrip mode shows the current zoom level (`Fit` or percent) in the top
  toolbar.

### Changed

- Project renamed from rustview to **comruvi** (ComfyUI Rust Viewer); config path
  is now `~/.config/comruvi/config.toml`.
- Metadata panel order is now stable: file, dimensions, model, LoRAs, prompts,
  workflow copy, then expandable other parameters.
- Positive and negative prompts are resolved from KSampler links instead of JSON
  node order. Identical embedded positive/negative values are explicitly marked.
- The active folder is highlighted in both the tree and favorites list; **↑ Up**
  navigates to the parent folder.
- Filmstrip drag-to-pan no longer snaps back after mouse movement stops.

### Known limitations

- JPEG EXIF/XMP and compressed PNG `zTXt` metadata are not yet parsed.
- Thumbnail generation is not yet cancelable.
