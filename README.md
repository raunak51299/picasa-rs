# picasa-rs

A fast, Picasa-inspired photo viewer for Windows: a borderless fullscreen
overlay that dims the desktop behind the photo so you can scrub through a
folder with the arrow keys or the on-screen side arrows. Clicking the
dimmed desktop drops into a
photo-sized window with a native title bar.

Built with Rust, [`winit`](https://crates.io/crates/winit),
[`wgpu`](https://crates.io/crates/wgpu), and [`egui`](https://crates.io/crates/egui).

## Features

- **Transparent backdrop** — the desktop shows through a 75% black scrim
  (configurable); the photo floats over your workspace.
- **Instant startup** — a native Win32 preview paints the scrim in ~20 ms and
  the first photo in ~0.1 s while the GPU initializes (~1 s of DX12 setup).
- **Smooth viewing** — cursor-anchored zoom (stays put under the pointer),
  drag panning (also at fit size, Picasa-style: drag a fitted photo
  anywhere; `0`/Fit recentres), critically damped motion, GPU mipmaps
  for clean downscaling.
- **EXIF-aware** — all 8 orientations applied (GPU for full-size, CPU for
  thumbnails); `I` opens a panel with camera data, every EXIF field by IFD,
  and a Google Maps link when GPS coordinates exist.
- **Folder browsing** — `Left`/`Right` with wrap-around, on-screen `‹`/`›`
  edge arrows, natural filename sort, neighbor prefetch, virtualized
  filmstrip (scroll the whole folder, thumbnails load lazily). The
  incoming photo appears instantly (thumbnail skeleton, then the full
  image) instead of flashing the blank backdrop. Drag-and-drop a file
  or folder to open it.
- **GPS density map** (`M` or the HUD **Map** button) — every geotagged
  photo in the folder plotted on a standard OpenStreetMap basemap (light
  tiles only), with a GPU density heatmap, a time-filterable histogram,
  hover previews, box selection by region, and click-to-open hand-off into
  the viewer. Lazily initialized on first use, so photo startup is
  unaffected.
- **Slideshow** — `Space`/`S`, 2–30 s interval (`[`/`]`), or the HUD
  **Slideshow** button, which opens a panel with the play/pause and
  interval controls; `Esc` stops without closing.
- **Animated photos** — GIF/WebP play with their frame delays, looping;
  files over 600 frames or 256 MiB fall back to the first frame.
- **Everyday actions** — Recycle Bin delete (`Delete`, with confirmation),
  copy image/path, open, reveal in Explorer, print (`C` panel or shortcuts).
- **Session rotation** — `R`/`L` rotates the view 90°; never rewrites the file.
- **One window per run** — relaunching focuses the existing viewer and opens
  the requested file there (named pipe hand-off).
- **Windowed mode** — clicking the dimmed desktop leaves fullscreen for a
  resizable, photo-sized window; native maximize returns to fullscreen.

Supported formats: JPEG, PNG, WebP, TIFF, BMP, GIF.

## Requirements

- Windows 10/11 (the viewer is Windows-only: transparency, startup preview,
  single-instance hand-off, and Recycle Bin all use Win32/DWM).
- Rust 1.95+ (edition 2024; locked dependencies require it) and a
  `wgpu`-supported GPU (DX12 on Windows).

```powershell
# MSVC (install Visual Studio C++ build tools first)
rustup default stable-x86_64-pc-windows-msvc
cargo build --release

# …or GNU (make sure a MinGW-w64 bin directory is on PATH)
rustup default stable-x86_64-pc-windows-gnu
$env:Path = "C:\path\to\mingw64\bin;$env:USERPROFILE\.cargo\bin;$env:Path"
cargo build --release
```

## Run

```powershell
cargo run --release -- "C:\Photos\holiday.jpg"   # a file…
cargo run --release -- "C:\Photos"               # …or a folder (first image)
.\target\release\picasa-rs.exe                   # no argument: first image in cwd
```

Logging follows `RUST_LOG` (e.g. `$env:RUST_LOG = "info"`). Release builds
have no console window; debug builds keep one.

## Controls

| Input | Action |
| :--- | :--- |
| `Left` / `Right`, `Home` / `End` | Previous / next (wraps), first / last |
| Click the `‹` / `›` side arrows | Previous / next photo |
| Mouse wheel | Zoom around the cursor |
| `Up` / `Down` | Zoom in / out around the centre |
| Drag | Pan — also at fit size (drag the photo anywhere); drag the filmstrip to scroll it |
| Double-click / `1`, `0` | Toggle fit ↔ 1:1, reset view |
| Drop a file or folder | Open it, rebuild the listing |
| `Space` / `S`, `[` / `]` | Slideshow play/pause, interval −/+ |
| `I`, `C` | Metadata panel, share panel |
| `Ctrl+C` / `Ctrl+Shift+C` | Copy image (EXIF-applied) / copy path |
| `Ctrl+E`, `Ctrl+Enter`, `Ctrl+P` | Show in Explorer, open default app, print |
| `Delete` | Move to Recycle Bin (asks first, unless disabled) |
| `R` / `L`, `Ctrl+Left/Right` | Rotate view 90° (session only) |
| `M` or HUD **Map** button | Open/close the GPS map (see below) |
| `F5` | Refresh folder listing, retry failures |
| `H` | Help hint |
| `Esc` | Stop slideshow, or close |
| `Q` | Close |
| Click outside the photo | Fullscreen → photo-sized window (inert when windowed) |
| Drag window edge/corner | Resize (windowed) |

HUD and filmstrip appear on real mouse movement and fade after 3 s idle;
the side arrows fade after 2 s, and stay while the pointer is in a side
edge zone or over an arrow.

**In Map mode** (`M`, `Esc`, or the top-right **Back to Photo** button
returns to the photo):

- Drag pans, mouse wheel zooms the map.
- The layer pill (top-right, next to **Back to Photo**) picks what the map
  emphasizes: `Auto` shows the density heatmap zoomed out and crossfades
  to dots/counted badges as you zoom in (11–13); `Heat` and `Pins` force
  one layer at every zoom.
- Hover a dot for a preview card (top-right); `Left`/`Right` cycle a
  co-located stack; clicking a dot (or the card) opens that photo in the
  viewer. Hovering alone never changes the current photo. Co-located
  photos collapse into counted badges on the map — clicking a badge pins
  a scrollable thumbnail grid (top-right) for the stack (in `Auto` while
  zoomed out on the heatmap, clicking a hotspot zooms into it first);
  clicking a tile opens that exact photo and scopes navigation to the stack.
- Right-click a dot: open its location in Google Maps, or copy its coordinates.
- Timeline panel (top-left): mouse wheel zooms the time axis around the
  cursor, drag the green handles to filter by date, drag the histogram to
  pan a zoomed axis. **View filtered** opens the filtered set in Photo
  mode as the navigation scope — clear it any time from the `Map filter`
  badge in the Photo-mode HUD.
- `Shift`+drag draws a box selection: **View selection** opens the boxed
  photos in the current folder in Photo mode as the navigation scope,
  **Copy paths** copies every
  boxed path (including subfolders when included). `Esc` cancels a drag in
  progress.
- `F5` rescans the folder; the header checkbox optionally includes
  subfolders in the scan (remembered across sessions).

## Preferences

Stored in `%APPDATA%\picasa-rs\config.toml` (created on first change):

```toml
slideshow_interval_secs = 4   # 2–30
scrim_opacity = 0.75          # 0.0 clear … 1.0 black
confirm_delete = true
map_include_subfolders = false  # map scan recurses into subfolders
```

Unknown keys are ignored; a malformed file falls back to defaults (logged).

## How it works

**Transparency.** The window is borderless-fullscreen with
`with_transparent(true)`. On Windows the renderer forces DX12 with wgpu's
DirectComposition path (`DxgiFromVisual`), the only presentation mode that
offers premultiplied alpha: clear to black at the scrim opacity, draw the
photo and UI premultiplied, and let DWM composite over the desktop. If the
compositor refuses `PreMultiplied`, it falls back to a near-black opaque
backdrop with a warning. Vulkan is avoided on Windows (crashes on some
Intel drivers during device creation).

**Startup.** Creating DX12 adapters/devices costs ~0.6–1.2 s before the
first pixel. A layered Win32 preview window therefore paints the scrim
(~20 ms) and the first photo (~0.1 s for a typical JPEG) on a worker
thread, then hands off to the GPU swapchain once it presents. The remaining
~1 s is DX12 initialization — the floor for a GPU-composited viewer.

**Delete safety.** Deletes go through the shell with `FOF_ALLOWUNDO`. If a
file cannot be recycled (network share, removable drive, too large for the
bin), Windows asks before destroying it permanently — the app never
auto-confirms that prompt.

**Map mode.** The map is built lazily on the first `M`/Map-button press —
nothing map-related runs during normal photo viewing. A background scan
reads GPS EXIF (and timestamps) for the folder, caching results in
`%LOCALAPPDATA%\picasa-rs\gps_cache.bin` (entries revalidated by file size
and mtime, so reopening a folder is fast; each scan prunes entries outside
the scanned set, and semantically invalid entries are dropped on load). Map tiles cache under
`%LOCALAPPDATA%\picasa-rs\tiles\` (bounded to 384 MiB: on map open a
background pass evicts the oldest tile files past the cap). Only tile x/y/z
requests leave the
machine, fetched from OpenStreetMap — no photo data or coordinates are
uploaded, and GPS leaves the device only when you explicitly choose
**Open in Google Maps**. Offline, dots, heatmap, timeline, and box
selection still work over not-yet-loaded tiles.

## Packaging

Windows installer helpers live in `packaging/windows/`:

- `install.ps1` — per-user install to `%LOCALAPPDATA%\Programs\picasa-rs`:
  ProgID, image file associations, Default Programs registration, and an
  "Open with picasa-rs" context menu. HKCU only; no admin rights.
- `uninstall.ps1` — removes the above; `-RemoveFiles` also deletes the
  install directory and picasa-rs's app-data directories (preferences in
  `%APPDATA%\picasa-rs`, GPS cache and tiles in `%LOCALAPPDATA%\picasa-rs`).
- `picasa-rs.ico` / `.rc` / `.svg` — app icon (embedded at build time via
  `windres` on GNU, `rc.exe` on MSVC).

```powershell
cd packaging\windows
.\install.ps1
```

Releases: push a `v*` tag and the Release workflow publishes the exe zip
(with SHA256) to GitHub Releases.

## Development

```powershell
cargo fmt
cargo clippy --all-targets
cargo test
cargo build --release
```

Tests cover EXIF orientation (all 8), natural sorting, camera smoothing,
cache eviction, loader queue behavior, the single-instance protocol, and
the map (spatial index, GPS cache, heatmap math, timeline ranges).

```
src/
  main.rs            CLI, single-instance launch, event loop bootstrap
  app/               window state & frame loop (mod.rs), input, UI panels,
                     loader events, caches, filmstrip, slideshow, animation
  loader/            priority worker queue (mod.rs), decoder (decode/EXIF/thumbs)
  map/               GPS scan cache, spatial index, scanner, wgpu heatmap,
                     timeline logic, map UI (basemap, hover card, box select)
  renderer/          wgpu surface & draw calls (mod.rs), quad/mipmap pipelines, shaders/
  viewer/            camera (zoom/pan/rotate), navigation (scan/sort)
  preview.rs         native layered startup preview (Windows)
  single_instance.rs mutex + named-pipe hand-off between launches
  delete.rs          Recycle Bin via the shell
  info.rs            EXIF reading/formatting for the info panel
  rotate.rs          JPEG EXIF orientation reading
  share.rs           clipboard, Explorer, open, print
  preferences.rs     config.toml load/save
  animation.rs       animated GIF/WebP playback timing
```

## Limitations

- Windows-only, by design. A few non-Windows fallbacks remain in the code
  but are unmaintained.
- No AVIF, HEIC/HEIF, or camera RAW decoding (each needs a native system
  library that couldn't be verified; see `docs/picasa-parity.md`).
- Images are capped at the GPU's maximum texture size (typically 8192 or
  16384 px); larger ones are downscaled before upload.
- Animations are capped at 600 frames / 256 MiB decoded.
- Map tiles are fetched from OpenStreetMap on the first visit to an area
  (then cached on disk); offline, the basemap stays blank while dots,
  heatmap, timeline, and box selection keep working.
- Single-folder viewer by design: no albums or library database (those were
  Picasa-the-manager features, not Photo Viewer ones). Photo browsing stays
  in one folder; the map scan alone can optionally include subfolders.
