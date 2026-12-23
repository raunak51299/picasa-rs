# picasa-rs

<p align="center">
  <img src="docs/images/viewer.png" alt="picasa-rs showing a 3D tropical island wallpaper photo fullscreen over the dimmed desktop visible in the margins, with the control bar and filmstrip" width="900">
</p>

A fast, minimal photo viewer for Windows, inspired by the classic Picasa
viewer. Photos open fullscreen over a dimmed, see-through desktop — scrub
through a folder with the arrow keys, zoom with the mouse wheel, and click
the dimmed background to drop into a normal photo-sized window.

It starts instantly, stays light on memory with large photos, and needs no
install. If you'd like double-clicking a photo to open it here, see
[Make it your default viewer](#make-it-your-default-photo-viewer) below.

## Quick start

### 1. Download and run it

1. Grab the latest `picasa-rs-<version>-windows-x64.zip` from
   [GitHub Releases](https://github.com/raunak51299/picasa-rs/releases).
2. Unzip it anywhere (e.g. your Downloads folder).
3. Run `picasa-rs.exe` with a photo or a folder:

   ```powershell
   .\picasa-rs.exe "C:\Photos\holiday.jpg"   # one photo
   .\picasa-rs.exe "C:\Photos"               # a folder (first photo)
   ```

   You can also drag a photo or folder onto the exe, or into the open
   viewer window. With no argument it opens the first image in the
   current folder.

### 2. Make it your default photo viewer

So photos open in picasa-rs when you double-click them:

1. In File Explorer, **right-click any photo** (for example a `.jpg`).
2. Choose **Open with → Choose another app**.
3. At the bottom, click **Look for another app on this PC**.
4. Browse to the folder you unzipped, select **`picasa-rs.exe`**, and
   click **Open**.
5. If Windows shows **Always use this app to open … files**, tick it
   before opening — that makes picasa-rs the default for that kind of
   photo from now on.

Leave the box unticked if you only want to open that one photo here this
time. The choice is per file type, so repeat for e.g. `.png` files if
Windows still opens those elsewhere.

Prefer it automatic? The installer script below registers picasa-rs for
all supported image types in one go.

### Optional: proper install

The release zip includes installer scripts (`installer\install.ps1`).
Running it installs picasa-rs per-user (no admin rights) to
`%LOCALAPPDATA%\Programs\picasa-rs`, registers the image file
associations, and adds an **Open with picasa-rs** entry to the Explorer
right-click menu. `uninstall.ps1` removes all of that (`-RemoveFiles`
also deletes its app-data folders).

## Using it

Move the mouse and the control bar, filmstrip, and side arrows appear;
they fade away after a couple of seconds idle. Everything else is
keyboard-first:

### Browse

| Input | Action |
| :--- | :--- |
| `←` / `→` | Previous / next photo (wraps around) |
| `Home` / `End` | First / last photo |
| Click the `‹` / `›` arrows at the screen edges | Previous / next |
| Scroll the filmstrip at the bottom | Jump anywhere in the folder |
| Drag a photo or folder into the window | Open it |

### Zoom and pan

| Input | Action |
| :--- | :--- |
| Mouse wheel | Zoom in/out around the cursor |
| `↑` / `↓` | Zoom in/out around the centre |
| Drag | Pan — this also works at fit size, like in Picasa |
| Double-click, `1`, or `0` | Toggle fit ↔ actual pixels (1:1), or reset the view |
| `R` / `L` | Rotate the view 90° (this session only) |
| `Ctrl+S` | Save the rotation permanently to the file (JPEGs via a lossless EXIF orientation rewrite) |
| Right-click the photo | Windows file context menu for that photo (Open with, Print, Properties, installed shell actions; the classic menu, as in Explorer's "Show more options") |

### Panels and actions

| Input | Action |
| :--- | :--- |
| `I` | Photo info: camera data, all EXIF fields, and a Google Maps link if the photo has GPS |
| `C` | Share panel: copy, open, reveal in Explorer, print |
| `Ctrl+C` / `Ctrl+Shift+C` | Copy the image / copy its file path |
| `Ctrl+E`, `Ctrl+Enter`, `Ctrl+P` | Show in Explorer, open in the default app, print |
| `Delete` | Move to the Recycle Bin (asks first, unless disabled in settings) |
| `F5` | Refresh the folder listing and retry anything that failed to load |
| `H` | Show a help hint |
| `Esc` or `Q` | Close (stops a slideshow first) |

### Slideshow and window

- `Space` or `S` starts/pauses the slideshow; `[` and `]` shorten/lengthen
  the interval (2–30 s). The **Slideshow** button on the control bar opens
  a panel with the same controls. `Esc` stops the show without closing.
- Clicking the dimmed background in fullscreen drops you into a
  borderless, resizable, photo-sized window. Its title bar is transparent
  and custom-drawn to blend with the backdrop — drag it to move the
  window, and its maximize button (or double-clicking it) returns to
  fullscreen. Dragging the window edges resizes it.
- Launching picasa-rs again while it's already open just focuses the
  existing window and opens the new photo there — there's only ever one
  picasa-rs window.

### GPS map (`M`)

Press `M` (or the **Map** button) to turn the whole folder into a map:

<p align="center">
  <img src="docs/images/map.png" alt="The GPS map showing 245 geotagged photos from a Gangtok trip as a density heatmap over Sikkim, with the date timeline and a hover preview card" width="900">
</p>

- Every geotagged photo is plotted on an OpenStreetMap basemap as a
  density heatmap when zoomed out, crossfading to dots and counted badges
  as you zoom in (`Auto` mode; `Heat`/`Pins` pin one layer).
- Hover a dot to preview that photo; `←`/`→` cycle co-located photos;
  click a dot (or a badge, then a tile) to open that photo in the viewer.
  The photo you came from is marked with a red pin.
- The timeline panel (top-left) filters photos by date: scroll to zoom
  the time axis, drag the green handles or the histogram to filter, then
  **View filtered** (or a box selection with `Shift`+drag) opens just
  those photos in Photo mode.
- Right-click a dot to open its location in Google Maps or copy its
  coordinates. `F5` rescans; the header checkbox optionally includes
  subfolders.
- `M`, `Esc`, or **Back to Photo** returns to the viewer. Nothing about
  the map loads until the first time you open it, so photo viewing stays
  instant.

Only basemap tile x/y/z requests ever leave your machine — photo data and
coordinates are never uploaded. GPS goes to Google Maps only when you
explicitly choose **Open in Google Maps**. Offline, dots, heatmap,
timeline, and box selection still work over not-yet-loaded tiles.

## Features

- **See-through fullscreen backdrop** — the desktop glows through a 75%
  black scrim (adjustable, see Settings) so photos float over your
  workspace.
- **Instant startup** — a native preview paints almost immediately, and
  the first photo follows in a fraction of a second while the GPU warms up.
- **Light on memory** — photos decode at the size they're shown at
  (JPEGs scale during decode, filmstrip thumbnails come from the photo's
  own embedded EXIF thumbnail when available, and full resolution is only
  decoded when you zoom in). Browsing 12 MP photos uses roughly 60% less
  memory than decoding everything at full size.
- **Smooth zoom and pan** — cursor-anchored zoom, critically damped
  motion, GPU mipmaps for clean downscaling, and EXIF orientation handled
  for all 8 variants.
- **Folder browsing** — natural filename sort, wrap-around navigation,
  neighbour prefetching, and a virtualized filmstrip that lazily loads
  thumbnails for huge folders. The next photo appears instantly
  (thumbnail first, then the sharp image) instead of flashing blank.
- **Animated photos** — GIF/WebP play with their frame delays; very large
  animations fall back to the first frame.
- **Safe deletes** — files go to the Recycle Bin through the shell; if a
  file can't be recycled, Windows asks before anything is destroyed.

Supported formats: JPEG, PNG, WebP, TIFF, BMP, GIF.

## Settings

The control bar's **Settings** button opens a panel with three tabs —
**Preferences** (slideshow interval, delete confirmation, map subfolder
scan), **Appearance** (backdrop dimming, applied live), and **About**
(version and project links); its **Reset to defaults** button restores
every preference. The same values live in
`%APPDATA%\picasa-rs\config.toml` (created the first time you change
something):

```toml
slideshow_interval_secs = 4   # 2–30
scrim_opacity = 0.75          # 0.0 clear … 1.0 black
confirm_delete = true
map_include_subfolders = false  # map scan recurses into subfolders
photo_cache_budget_mb = 512     # cached photo textures, MiB
decode_budget_mb = 512          # in-flight decode reservations, MiB
photo_cache_radius = 4          # neighbouring photos kept each side
```

Unknown keys are ignored; a malformed file falls back to defaults.

## Building from source

End users don't need any of this — the release zip is ready to run.
To build, you need Windows 10/11, Rust 1.95+, and a GPU with DX12 support
(nearly anything made in the last decade):

```powershell
# MSVC (install the Visual Studio C++ build tools first)
rustup default stable-x86_64-pc-windows-msvc
cargo build --release

# …or GNU (make sure a MinGW-w64 bin directory is on PATH)
rustup default stable-x86_64-pc-windows-gnu
$env:Path = "C:\path\to\mingw64\bin;$env:USERPROFILE\.cargo\bin;$env:Path"
cargo build --release
```

Run it with:

```powershell
cargo run --release -- "C:\Photos\holiday.jpg"   # a file…
cargo run --release -- "C:\Photos"               # …or a folder
```

Logging follows `RUST_LOG` (e.g. `$env:RUST_LOG = "info"`). Release
builds have no console window; debug builds keep one.

## For developers

**How it works.** The window is borderless-fullscreen and transparent. On
Windows the renderer forces DX12 with wgpu's DirectComposition path — the
only presentation mode offering premultiplied alpha — clears to black at
the scrim opacity, draws the photo and UI premultiplied, and lets DWM
composite over the desktop. (Vulkan is avoided on Windows: it crashes on
some Intel drivers during device creation.) Because creating DX12
adapters takes ~1 s, a layered Win32 preview window paints the scrim and
first photo on a worker thread and hands off to the GPU swapchain once it
presents. The GPS map is built lazily on first use; its scan results
cache in `%LOCALAPPDATA%\picasa-rs\gps_cache.bin` (revalidated by size
and mtime) and tiles under `%LOCALAPPDATA%\picasa-rs\tiles\` (capped at
384 MiB, oldest evicted first).

**Packaging.** `packaging/windows/` holds `install.ps1`/`uninstall.ps1`
(per-user install, ProgID, file associations, Default Programs
registration, "Open with picasa-rs" menu — HKCU only, no admin) and the
app icon (`picasa-rs.ico`/`.rc`/`.svg`, embedded at build time). Releases:
push a `v*` tag and the Release workflow publishes the exe zip (with
SHA256) to GitHub Releases.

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
  rotate.rs          JPEG EXIF orientation read/write (lossless saves)
  save_rotation.rs   permanent rotation saves (Ctrl+S)
  share.rs           clipboard, Explorer, open, print
  preferences.rs     config.toml load/save
  animation.rs       animated GIF/WebP playback timing
```

## Limitations

- Windows-only, by design.
- No AVIF, HEIC/HEIF, or camera RAW decoding.
- Images larger than the GPU's maximum texture size (typically 8192 or
  16384 px) are downscaled before upload.
- Animations are capped at 600 frames / 256 MiB decoded.
- Map tiles download from OpenStreetMap on first visit to an area and
  then cache on disk; offline, the basemap stays blank while everything
  else in Map mode still works. The cached-only option (Settings →
  Preferences → "Map tiles: cached only") turns downloads off entirely
  and reuses the cache, so previously visited areas keep their basemap
  fully offline.
- Single-folder viewer by design: no albums or library database. Photo
  browsing stays in one folder; the map scan alone can optionally include
  subfolders.

## License

MIT — see [LICENSE](LICENSE).
