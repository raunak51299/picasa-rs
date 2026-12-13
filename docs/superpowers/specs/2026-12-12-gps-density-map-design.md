# Design: GPS Density Map & `gpspix`-Style Explorer for picasa-rs

- **Status:** ready for builder check
- **Date:** 2026-12-12
- **Source spec:** user-provided `gps_density_map_implementation_spec.md` (phases 1–4, all in scope)
- **Chosen approach:** A — spec stack (see Approaches)

## Intent

Add a native map mode to the existing `picasa-rs.exe`: press `M` (or the HUD
map button), see where the current folder's photos were taken — basemap tiles,
a GPU density heatmap, a draggable timeline filter, hover thumbnail previews
with stack cycling, box selection, and one-click hand-off back to the photo
viewer at the exact image. No webview, no second executable, no effect on
normal photo launch.

## Goals

- Lazy map subsystem: zero scan/cache/tile/GPU-heatmap work until first `M`.
- Fast repeat opens: persistent binary GPS cache; 5,000-photo folder reopens
  in < 100 ms of map-visible work (cache load + index build, excluding tile
  pixels that arrive async).
- 60+ fps pan/zoom with the heatmap over typical folders (thousands of points).
- Log-scaled heatmap so a 10–20 photo trip stays visible next to a 2,000+
  photo home cluster.
- Clicking a dot/hover card in the map opens that exact photo, EXIF-oriented,
  in the viewer; optional scoped Next/Prev over the map-filtered set.
- Timeline, hover stack cycling, box select, context menu (Google Maps /
  copy coordinates) per source spec §4.5–4.6.

## Non-goals

- No standalone map executable, no webview/browser embedding.
- No GPS editing, no clustering-badge algorithms beyond simple dots,
  no offline-tile pack management UI, no cloud sync.
- No change to photo-mode behavior, startup preview, or single-instance IPC
  other than the additions below.
- No HEIC/non-Windows work (app is Windows-only; supported formats are
  whatever `decoder::is_supported` already accepts).

## Anti-goals (must not happen)

- Map code runs at startup, or map dependencies' runtime initialization
  (e.g. a tokio runtime for tiles) happens before first `M`.
- Idle GPU/CPU spin in Map mode: when tiles are settled and no scan is
  running, `about_to_wait` must sleep via the existing egui repaint-delay
  scheduling, exactly as in Photo mode.
- A map interaction (pan, box-drag, wheel) silently also photo-pans/zooms.

## Constraints from the source spec

- Native `winit` + `wgpu` + `egui` rendering only; heatmap via
  `egui_wgpu::Callback` 2-pass pipeline (Option A in spec §4.4).
- Background threads for walking/EXIF/cache I/O; UI thread receives batches
  over channels.
- Cache at `%LOCALAPPDATA%\picasa-rs\gps_cache.bin`, atomic write (tmp+rename).
- Zoom-adaptive crossfade: heatmap full `< 13`, fading `13..=15`, off `>= 16`
  with egui dots instead.

## Relevant current state (reuse, don't rewrite)

- `src/info.rs`: validated GPS parsing (`gps_position`, DMS conversion,
  hemisphere/range checks), Google Maps URL builder, EXIF date validation.
  The GPS core must be extracted to `pub(crate)` and reused by the scanner.
- `src/rotate.rs`: `read_orientation_file` (streaming EXIF orientation) is
  reusable; scanner may still read orientation from the same EXIF parse it
  already does for GPS to avoid opening files twice.
- `kamadak-exif 0.6`, `egui-wgpu 0.37`, `bytemuck 1`, `arboard 3` are already
  dependencies. `bytemuck` needs its `derive` feature for `Pod` derives.
- `src/app/mod.rs`: `App` state machine, `UserEvent` + `EventLoopProxy`,
  `spawn_job`/`JobResult` background-job system, `about_to_wait` scheduling
  (idle-GPU fix), `UiAction` enum, HUD in `src/app/ui.rs`, input in
  `src/app/input.rs` + `src/app/events.rs`.
- `src/viewer/navigation.rs`: `Navigation` is a single non-recursive folder
  listing, natural-sorted. Map scanning is separate; hand-off must handle
  photos that are not in the current listing.
- `src/loader/mod.rs`: thumbnail requests are index-based and staleness is
  judged by distance from the current photo — hover thumbs for map photos
  outside that radius would be dropped. Needs an unindexed thumb path.
- `src/preferences.rs`: config lives in `%APPDATA%\picasa-rs\config.toml`
  (flat TOML, per-key tolerant parse, fsync-then-rename save). GPS cache and
  tiles go in `%LOCALAPPDATA%` instead (cache-class data), per spec.
- `src/renderer/mod.rs`: DX12/DirectComposition transparent surface; egui is
  rendered through `egui_wgpu::Renderer`, which owns persistent
  `CallbackResources` across frames — the heatmap callback lives there, no
  renderer restructuring expected.
- `src/share.rs`: `open_url` (shell-open Google Maps), clipboard helpers —
  reuse for context menu and Copy Paths.

## Approaches considered

**A — Spec stack (chosen).** `walkers 0.67` (pinned: matches egui 0.37 and
rust-version 1.95; 0.68 requires egui 0.38) for slippy tiles/pan/zoom with
disk caching; `rstar` spatial index; `jwalk` + `rayon` parallel scan;
`serde` + `bincode` cache; 2-pass `egui_wgpu::Callback` heatmap. Modules
under new `src/map/`. Fastest complete path; costs are reqwest+tokio linked
(via walkers) but only constructed on first `M`, and one GPU-integration risk
(callback vs. our renderer), spiked early with a defined fallback.

**B — DIY tiles/index/cache (rejected).** Hand-written tile fetch+render,
linear point scan, custom cache format. Fewer deps, but reimplementing
slippy-map behavior (missing tiles, DPR, cache eviction, zoom math against
the widget) is large, fiddly, and user-invisible.

**C — Painter-splat heatmap (rejected as primary).** egui `Painter` circles
instead of a wgpu pass. Simpler, but likely misses 60 fps at 5,000+ points
and drops the spec's headline GPU pipeline. Retained only as the documented
fallback if the callback spike fails on the target renderer.

### Deviations from the source spec text (decided)

1. Scanner uses the existing seekable `BufReader` + `read_from_container`
   header parse (as `info.rs` does) instead of a fixed 64 KiB slice: still
   header-only (kamadak never decodes pixels), but does not miss EXIF that
   starts late in a file. Per-file `catch_unwind` guards corrupt inputs.
2. Cache stores negative entries (file seen, no GPS) alongside geotagged
   ones, keyed the same way. Without this every folder reopen re-parses
   headers for every non-geotagged photo and blows the < 100 ms goal.
   Mercator coordinates are derived from lat/lon on load, not stored.
3. Map is a full-window panel, not a 92% modal: simpler walkers sizing,
   timeline docking, and heatmap-rect math. The dimmed-desktop backdrop is
   simply not drawn in Map mode.
4. Recursive scanning defaults **off** (current folder only, matching
   `Navigation`) with a persisted in-map toggle; toggling rescans.
5. Basemap choice and the recursive toggle persist in preferences
   (`map_basemap = "osm"|"dark"`, `map_include_subfolders = bool`), using
   the existing tolerant TOML parser. Timeline range and map center are
   session-only.
6. The map root **follows the viewer folder** (decided in design review):
   the map has no independent root. Opening a subfolder photo from the map
   rebuilds the viewer listing for that folder, and entering the map again
   re-scans rooted there. Consequently a navigation scope only ever
   contains current-folder paths, and scope-creating button counts report
   the in-folder scope size, never the tree-wide filtered total.

## Module design

```text
src/map/
├── mod.rs        # MapState, ViewMode helpers, lazy init, scan lifecycle
├── scanner.rs    # walk + parallel header EXIF scan, cache merge/write
├── cache.rs      # CacheEntry/GeoData serde model, load/save (atomic)
├── spatial.rs    # Web Mercator projection, viewport math, rstar wrapper
├── heatmap.rs    # egui_wgpu::Callback 2-pass pipeline + pure math helpers
├── timeline.rs   # histogram computation + pure range-clamp logic
└── ui.rs         # walkers::Map panel, hover card, box select, menus
```

### `src/map/mod.rs` — state & lifecycle

`App` gains `view_mode: ViewMode` (`Photo` default) and
`map_state: Option<MapState>` (created only on first toggle to Map), plus
`map_scope: Option<Vec<PathBuf>>` for scoped navigation (App-level, since it
steers `navigate_by`).

`MapState` fields (builder may adjust internals, not behavior):

- `tiles: walkers::HttpTiles`, `memory: walkers::MapMemory`,
  `basemap: Basemap { Osm, Dark }`, `include_subfolders: bool`.
- `photos: Vec<GeoPhoto>` (geotagged only, for the active scan root),
  `tree: rstar::RTree<[f64; 2]>` over point indices into `photos`
  (store `(point, index)` entries; bulk-rebuilt on scan completion).
- `scan: Option<ScanHandle>` — generation, cancellation `Arc<AtomicBool>`,
  `std::sync::mpsc::Receiver<ScanMsg>`, root, recursive flag, done/total.
- `time_range: (i64, i64)`, `histogram: Vec<u32>` (120 bins, timeline.rs).
- `hover: Option<HoverState { stack: Vec<PathBuf>, index: usize }>` —
  stack sorted by screen distance at query time.
- `box_drag: Option<BoxDrag { start_px, current_px, start_mercator }>` and
  `box_paths: Option<Vec<PathBuf>>` (result shown in the action bar).
- `map_thumbs: HashMap<PathBuf, egui::TextureHandle>` + eviction order
  (`VecDeque<PathBuf>`, cap 64), `thumb_wanted: HashSet<PathBuf>`.
- `heatmap_cache: Option<(ViewportKey, Arc<Vec<PointInstance>>)>` so a
  static map doesn't rebuild instance buffers every frame.

Lazy init on first `M` (all on/after the toggle, scanning/loading off-thread):

1. Resolve `%LOCALAPPDATA%\picasa-rs\` (fallback: config dir's parent under
   `%APPDATA%`); create it plus `tiles\` subdir.
2. Build `HttpTiles` for the persisted basemap with disk cache in `tiles\`
   and `User-Agent: picasa-rs/<version>`.
3. Center on the current photo if it ends up geotagged; else first cached
   photo under the root; else a world view (zoom ~2 at 20°N, 0°E).
4. Start a scan of the current photo's directory (recursive per toggle);
   the persistent cache is loaded inside the scanner thread.

Scan lifecycle: starting a scan clears `photos`/hover/box/scope, bumps the
generation, cancels any prior token, and resets the timeline. Batches append
photos and insert into the R-tree incrementally; `Done` triggers a
`bulk_load` rebuild, histogram/range recomputation, and an info log
(`map scan: N geotagged / M files in X ms`). The UI polls the channel every
frame (`poll_map_scan` on App) regardless of mode, so a scan started in Map
mode keeps populating if the user flips back to Photo. Folder changes while
in Map mode (drop/single-instance open completion) restart the scan for the
new root. Leaving Map mode does **not** cancel a running scan.

### `src/map/cache.rs`

```rust
pub struct GeoData { pub lat: f64, pub lon: f64,
                     pub timestamp: i64, pub orientation: u8 }
pub struct CacheEntry { pub path: PathBuf, pub file_size: u64, pub mtime: i64,
                        pub geo: Option<GeoData> }
```

File format: 8-byte magic `PCRSGPS1`, `u32` version (=1), then
`bincode` (serde feature) of `Vec<CacheEntry>`. Encoding uses
`config::standard()`; **decoding must use
`config::standard().with_limit::<{ 128 * 1024 * 1024 }>()`**, and the file
length is checked against the same 128 MiB cap *before* decoding — a
corrupt file with a bogus Vec length prefix must degrade to warn + empty,
never an OOM abort (covered by a crafted-bytes unit test). Additionally the
Vec length prefix is parsed and bounded before serde decoding
(`claimed ≤ min(remaining_bytes / 4, 1_000_000)`): verified in bincode
2.0.1 source that the serde `SeqAccess::size_hint` returns the claimed
length unclamped and serde allocates from it before any byte limit is
consulted, so `with_limit` alone is not sufficient. Wrong
magic/version or decode error → warn-log and start empty (next completion
overwrites). bincode's native `Encode`/`Decode` derives were considered to
drop serde entirely, but the serde path stays: serde's `PathBuf` impl is
guaranteed, native-derive support for it is not verified — revisit only if
the Phase 0 spike proves it (not required). Save: write `<file>.tmp-<pid>` in the same directory,
`sync_all`, rename — the `preferences::save_to` pattern. The cache is
global across folders under one file; entries for other folders are kept in
the file but only entries under the active root enter `photos`.

### `src/map/scanner.rs`

One dedicated thread per scan (not the one-shot job pool — this is a long,
streaming operation), coordinating:

1. **Walk:** collect supported-image paths first (so `total` is known for
   progress). Non-recursive: `std::fs::read_dir`. Recursive: `jwalk`
   (parallel walk, no symlink following). Filter via
   `decoder::is_supported`, same as `list_images`. Ignore walk errors
   per-entry, warn once per directory. Paths are always the walkers'
   root-prefixed entry paths derived from nav paths — **never
   `canonicalize()`** (it yields `\\?\` verbatim paths on Windows, which
   never equal the plain paths `Navigation` holds, silently breaking
   cache lookups and hand-off matching).
2. **Load** the cache file into `HashMap<PathBuf, CacheEntry>` (in-thread).
3. **Process** with rayon `par_iter`: check cancellation per file; cache hit
   (`file_size`+`mtime` match) reuses the entry; miss parses headers:
   `BufReader<File>` → kamadak `read_from_container` → extracted
   `info::gps_coordinates(&exif)`, orientation (1..=8, else 1), timestamp
   (EXIF `DateTimeOriginal` → `DateTimeDigitized` → `DateTime` → mtime).
   Each file wrapped in `catch_unwind`; a failure yields a negative entry.
   Local per-thread buffers flush at 256 files: geotagged results go out as
   `ScanMsg::Batch`, scanned counts as `ScanMsg::Progress(done, total)`
   (global atomic counter; send on multiples of 512 — progress is cosmetic).
   Cache updates accumulate in `Arc<Mutex<Vec<CacheEntry>>>`.
4. **Finish:** merge updates into the loaded map, save cache atomically,
   send `ScanMsg::Done { generation, geotagged, scanned }`. If cancelled,
   exit silently without writing (a half-merged cache is still valid, but
   the next scan will redo the work — simpler and safe).

Wake-ups: the scanner holds a cloned `EventLoopProxy<UserEvent>` and sends
a new `UserEvent::MapScanWake` after each batch so the UI thread drains the
channel promptly even when idle; per-frame polling is the backstop.

EXIF datetime → Unix seconds: new `pub fn` in `info.rs` beside
`format_exif_date`, strict validation mirroring it (ranges, digit counts),
then a days-from-civil conversion (proleptic Gregorian, Howard Hinnant's
algorithm — no chrono dependency). Timestamps are naive local wall time
treated as if UTC; only ordering/filtering consistency matters. mtime
fallback: `SystemTime` → seconds since epoch (negative before 1970 handled
without panic).

### `src/map/spatial.rs`

- `latlon_to_mercator(lat, lon) -> [f64; 2]`: clamp lat to
  ±85.05112878; `x = (lon+180)/360`; `y = (1 − ln(tan φ + sec φ)/π)/2`.
  Normalized [0,1], y increasing **southward** (screen-down). Inverse
  provided for completeness/tests.
- **Viewport math comes from `walkers::Projector`, not hand-rolled span
  formulas.** Inside `Map::show`'s closure (see `ui.rs`) the projector
  knows the exact tile projection: `projector.zoom()`,
  `projector.project(Position) -> Vec2` (egui points for dots),
  `projector.unproject(Vec2) -> Position` (cursor → lat/lon), and
  `projector.map_rect()`. Viewport mercator bounds for queries/uniforms are
  `unproject` of the rect's two corners through `latlon_to_mercator`,
  x wrap-clamped to [0,1] (dateline-spanning views out of scope). Manual
  `256 × 2^zoom` span math is **not** used in production paths — it can
  drift from the tiles; the pure lat/lon ↔ mercator fns above are the only
  hand-rolled projection, unit-tested by round-trip.
- Queries (all take `time_range: (i64, i64)` and post-filter by timestamp —
  the R-tree is spatial only):
  - `query_viewport(min, max, range) -> Vec<u32>` (photo indices),
  - `query_nearest_stack(point, radius_mercator, range) -> Vec<u32>`
    sorted by **(squared distance, path)** — envelope intersection within
    the radius rect, then sort with the path tie-break so co-located
    bursts (identical coordinates) produce a deterministic stack order
    that doesn't jitter between frames,
  - `query_box(min, max, range) -> Vec<PathBuf>`.
  Implementation: `tree.locate_in_envelope` / intersection iterators mapped
  through an index, timestamps checked against `photos[idx]`.

### `src/map/heatmap.rs`

Callback data created per frame in `ui.rs`:
`HeatmapPaint { uniforms: HeatmapUniforms, points: Arc<Vec<PointInstance>> }`
implementing `egui_wgpu::CallbackTrait`, registered via
`egui_wgpu::Callback::new_paint_callback(rect, paint)`. The split between
the two phases is dictated by the trait: `prepare()` runs **before** egui's
render pass with access to a `wgpu::CommandEncoder`; `paint()` runs
**inside** egui's active pass. Pass 1 therefore runs in `prepare()`, Pass 2
in `paint()` — never try to begin an offscreen pass inside `paint()`.

Resources in `CallbackResources` (created lazily on first prepare):

- `accum_pipeline`, `composite_pipeline`, `sampler` (linear, clamp),
  `uniform_buffer` (single, rewritten per frame), `instance_buffer`
  (grown by doubling, never shrunk mid-session), `density_texture/view`
  (recreated when quantized half-res size changes),
  `accum_bind_group` / `composite_bind_group` (rebuilt with texture).
- Density format: `R16Float` on DX12 (the Windows target). Fallback rule:
  if the adapter backend is not DX12, use `Rgba16Float` (density in `.r`,
  all shader math reads `.r`). The dev machine + CI runners are DX12;
  verify in the Phase 2 spike and log the chosen format.

Pass 1 (accumulation) runs in **`prepare()`**: record a render pass on the
provided egui encoder targeting the density texture (return an empty
`Vec<CommandBuffer>`), cleared to 0; additive blend (`One`/`One`, `Add`);
vertex shader expands 6 vertices per instance around the point's NDC
position by `point_radius_px / texture_size`; fragment discards `r² > 1`,
outputs `exp(−r²·3.5)·weight` (weight = 1.0 today). Ordering against
Pass 2 is already guaranteed by our renderer: `renderer/mod.rs` calls
`update_buffers` (which invokes `prepare`) on the frame encoder *before*
`begin_render_pass`, and submits any returned user command buffers before
the frame encoder — so Pass 1 always lands before `paint()`.

Pass 2 (composite) runs in **`paint()` only**: fullscreen triangle;
fragment samples the density with
`textureSample(density_tex, linear_sampler, uv)` — **never `textureLoad`**,
which would skip the sampler and show 2×2 stair-stepping on the half-res
texture; bilinear sampling is the free smoothing. Here
`uv = (@builtin(position).xy − rect_min) / rect_size` with `rect_min` /
`rect_size` in **physical pixels**; discard when a component falls outside
`0.0..=1.0`. Then: discard below `d < 0.01`;
`t = clamp(ln(1+d)/ln(1+d_max), 0, 1)`; 5-stop ramp from the spec §4.4
(transparent → blue → cyan/green → yellow → red) via successive `mix`;
alpha multiplied by `opacity`; standard alpha blending onto the egui pass.
egui clips the callback to the panel rect, so pass 2 scissoring is free.

**DPI:** egui `Rect`s (including the callback rect) are logical points,
while `@builtin(position)` and the framebuffer are physical pixels — at
125 %/150 % Windows scaling, mixing them shifts/crops the heatmap. The
callback stores the logical map rect; `prepare()` multiplies it by
`screen_descriptor.pixels_per_point` (the same conversion egui itself uses
for `viewport_in_pixels`/scissor) to fill the physical-pixel uniforms.
Uniforms extend the spec struct with `rect_min` and `rect_size` (physical
px, Pass 2 `uv`); the spec's `viewport_size` is the density texture's
physical size (Pass 1 offsets); there is no `tex_size` uniform (normalized
`uv` makes it unnecessary). Keep `Pod`/`Zeroable` derives — `bytemuck`
`derive` feature. Pure helpers, unit-tested, live outside the shader:

- `zoom_opacity(zoom) -> f32`: 1 below 13; smoothstep 1→0.25 across
  13..=15; 0.25→0 across 15..16; 0 at ≥16. (Spec bands, interpolated.)
- `point_radius_px(zoom) -> f32`: screen-space radius growing with zoom,
  clamped (start: `clamp(10 × 2^((zoom−10)/3), 12, 56)`; builder tunes by
  eye in smoke and may adjust constants — behavior contract is monotonic
  growth + clamp).
- `estimate_dmax(visible_count, radius_px, rect_size_px) -> f32`:
  adaptive normalizer for the log scale (start:
  `clamp(sqrt(count) × 8, 8, 512)`); must keep a 15-photo cluster visibly
  cyan/green next to a 2,000-photo cluster (acceptance-tested by eye with
  synthetic clusters + the pure fns' monotonicity unit tests).

Texture is rendered at half resolution (rect physical px / 2, min 1×1) —
natural softness and cheaper fills; radius uniform is in texture px
(screen radius / 2). Instance data is rebuilt only when the cache key
(viewport mercator bounds quantized, time range, photo generation) changes.

### `src/map/timeline.rs`

- `histogram(timestamps range, photos) -> (Vec<u32>, (i64, i64))`: 120 bins
  over `[min_ts, max_ts]`; timestamp == max lands in the last bin; empty
  input → zero bins and `(0, 0)`; single timestamp → full range degenerate
  handled by expanding to a 1-second span.
- Pure clamp: `clamp_range(start, end, full) -> (i64, i64)` enforcing
  `full_min ≤ start ≤ end ≤ full_max` with a minimum gap of one bin when
  full span > 0 (Reset restores full). Dragging a handle maps pointer x
  fraction → timestamp linearly.
- UI (in `ui.rs` or here): 60 px docked strip — bar chart via `Painter`,
  two handle rects `Sense::drag`, dimmed regions outside the range,
  date labels at ends (formatted `YYYY-MM-DD` from the naive-unix
  timestamps), **Reset** button, and a **View filtered (N)** button that
  sets the App-level map scope (see hand-off). **N is the scope size** —
  filtered photos intersected with the current viewer folder's listing —
  so the button never promises stepping through subfolder photos (map
  root follows the viewer folder, deviation 6). Recomputed when `photos`
  changes; live range changes update queries immediately (no rebuild —
  filtering is a post-filter).

### `src/map/ui.rs`

Rendered instead of the photo HUD/filmstrip when `view_mode == Map`
(photo quad is skipped in the render branch):

- **Panel:** full-window `egui::CentralPanel` with opaque dark fill
  (heatmap alpha-blends over tiles; a transparent panel would composite
  against the desktop and look broken). Top-left title/status chip:
  basemap segmented pill (OSM Standard | Dark Matter) top-right;
  `Include subfolders` toggle; scan progress (`Scanning… 1,240 / 5,000`)
  while running; empty-state text when a completed scan found no geotagged
  photos. Attribution string shown small at bottom-right (OSM requirement).
- **Basemap:** OSM `https://tile.openstreetmap.org/{z}/{x}/{y}.png`;
  Carto dark `https://{s}.basemaps.cartocdn.com/dark_all/{z}/{x}/{y}.png`.
  In walkers 0.67 construction is `HttpTiles::new(source, egui_ctx)` with
  `walkers::sources::*` built-ins and `HttpOptions` for cache dir/headers
  (User-Agent) — the Phase 0 spike confirms the exact source constructors
  for both basemaps, including `{s}` subdomain handling; if a style has no
  built-in source, build it via the `HttpSource`/`TiledSource` API behind
  `HttpTiles` (same disk-cache + UA rules). Switching basemaps rebuilds
  `HttpTiles` (disk cache shared; in-memory tiles reset) and persists the
  choice.
- **Map widget:** rendered with
  `Map::new(Some(&mut tiles), &mut memory, my_position).zoom_with_ctrl(false).show(ui, |ui, _response, projector, _memory| …)`
  — plain wheel zooms like the rest of the viewer (walkers' native default
  is ctrl+wheel). All screen↔geo conversions happen **inside this closure**
  where the `Projector` lives: dots at `projector.project(lon_lat(..))`,
  hover/box via `projector.unproject(point)`, zoom via `projector.zoom()`,
  bounds via unprojected rect corners. `my_position` is the center target
  (current photo if geotagged, else first geotagged, else world fallback);
  the widget follows it until the user drags (detached state), and explicit
  re-centering (first entry, re-root) calls `memory.center_at(pos)`.
- **Order inside the panel:** `walkers::Map` (via `show`) → heatmap
  callback (rect = map rect) → egui dots (zoom ≥ 16, or the fading
  mid-band) → hover card / box rect / menus. One `Painter` layer sequence;
  callback paints where added (inside the `show` closure, after tiles).
- **Dots:** `query_viewport` circles at projector-projected points
  (~5 px, white border/dark fill; current-photo marker ringed accent
  color). If > 4,000 visible, stride-subsample for display only
  (hover/click still query the full stack). Click hit-testing is manual
  (below), not per-dot widgets.
- **Hover:** cursor in map rect → `projector.unproject(cursor)` → mercator
  point, radius from unprojecting a 12 px x-offset (zoom/latitude-robust) →
  `query_nearest_stack`. Non-empty stack (and not box-dragging) shows the
  card: `egui::Area` fixed at the **top-right** of the map (user override
  2026-12-13, gpspix-style; supersedes the near-cursor placement) with the
  oriented thumbnail (request on first sight of a
  path; placeholder while loading), filename, formatted date, and
  `1 / N` badge when N > 1. `←`/`→` while hovering cycles — the guaranteed
  path. Wheel-over-card cycling is best-effort only: with
  `zoom_with_ctrl(false)` plain wheel zooms the map, so the card may not
  be able to claim scroll events without double-zooming (spike decides;
  arrows must work regardless).
  Stack identity is the sorted path list (distance, then path — see
  `spatial.rs`); the index clamps when the stack changes under the cursor
  (pan/zoom/time-filter).
- **Click hand-off:** pointer press/release inside the map rect with
  < 5 px travel (avoids firing after a pan) and a non-empty hover stack →
  `App::open_map_photo` on the **currently displayed** photo
  (`stack[hover.index]` — after wheel/arrow cycling, the card's photo is
  the selection, not the nearest one). Clicking the card itself behaves
  identically.
- **Box select:** `Shift`+press starts `box_drag` (screen rect drawn live);
  endpoints are converted to mercator at their own moments inside the
  `show` closure (press point unprojected through that frame's
  `Projector` and stored as mercator; release point likewise), so the
  result stays geographically correct even if walkers also pans during the
  drag — the spike should try to suppress that pan, but correctness must
  not depend on it. Release → `query_box` → action bar (top-center of the
  map; the timeline panel floats top-left since the Task 11 revision)
  showing the total found, with: **View selection (M)** where M is the
  in-current-folder count that would actually become the scope (disabled
  when M = 0; scope follows the viewer folder, deviation 6), **Copy paths**
  (newline-joined paths of the *entire* box result, tree-wide — copying is
  not scope-bound — via `share::copy_text`), **Clear**. Esc cancels an
  active drag.
- **Context menu:** right-click with a non-empty stack → small menu Area at
  the cursor, acting on the **currently displayed** photo
  (`stack[hover.index]`, same selection rule as click hand-off):
  **Open in Google Maps** (`share::open_url` with the
  `info.rs` URL format, via `spawn_job` shell pattern) and
  **Copy coordinates** (`{lat:.6}, {lon:.6}` via `share::copy_text`).
  Right-click without a stack does nothing.

### App integration (`src/app/mod.rs`, `input.rs`, `events.rs`, `ui.rs`)

- `toggle_map()`: Photo→Map stops the slideshow, closes info/share panels,
  lazily creates `MapState` on first entry (logs `map initialized in X ms`
  with startup-relative timing), starts a scan if none is running for the
  current root. Map→Photo just flips the mode (state retained).
- Key gate at the top of `handle_key` (after the delete-confirmation gate):
  in Map mode, `M`/`Esc` → Photo; `Q` still quits; `←`/`→` cycle the hover
  stack when hovering; `F5` rescans the map root; everything else is
  ignored (walkers owns zoom/pan keys via egui input). In Photo mode, `M`
  toggles to Map. HUD gains a Map button (`UiAction::ToggleMap`); help
  overlay gains an `M` line.
- Mouse: in Map mode the photo handlers (drag-pan, click-to-window,
  double-click zoom, wheel, resize-cursor) are suppressed except borderless
  resize edges (still needed to resize the window). egui still receives
  events normally for walkers/UI. `CursorLeft` cleanup unchanged.
- Render branch: Map mode skips the photo quad and photo HUD/filmstrip;
  ambient animations (animation playback) pause (existing stale-playback
  guard already stops uploads when the photo isn't current — ensure entering
  Map doesn't fight it; simplest: playback resumes on return).
- `open_map_photo(path)`: if `nav.index_of(path)` hits, `set_current` +
  `on_current_changed`; else reuse the existing open-path machinery
  (folder-scan job → `Navigation::from_listing` selecting the file) and
  clear the scope. Switches to Photo mode either way. The resulting
  `FolderScanned` completion re-roots the map scan at the new viewer
  folder (deviation 6): scope clears, the timeline range is retained but
  clamped to the new histogram's full range, and `MapState` re-centers on
  the now-current photo when that scan completes if it is geotagged
  (pending-center flag consumed on `Done`).
- Scoped navigation: `map_scope: Option<Vec<PathBuf>>` ordered by current
  nav order, containing only paths present in `nav`. `navigate_by` steps
  within the scope (wrapping) when set and non-empty, falling back to
  normal nav behavior otherwise. Set by timeline **View filtered** and box
  **View selection** (both intersect their result with nav paths, and their
  button counts report that intersection size; subfolder photos are never
  scope members — clicking one re-roots per deviation 6 instead; empty
  intersection → toast, no scope). Photo-mode HUD shows a dismissible badge
  `Map filter: N photos [Clear]`; clearing returns to full nav. Opening a
  different folder (drop/IPC) clears the scope.
- Folder-scan completion (`FolderScanned` handling): if `map_state` exists,
  cancel + restart the map scan for the new root (and clear scope).
- `UserEvent::MapScanWake` added; `poll_map_scan()` drains the channel,
  applies batches/progress/done, requests redraw on change. Called from the
  frame path regardless of mode (cheap `try_recv` loop when no scan runs).

### Loader change (`src/loader/mod.rs`)

Add `request_map_thumb(path, priority)` mirroring `request_thumb` but with
index sentinel `usize::MAX`; `is_stale` returns false for `Thumb` jobs with
the sentinel (dedup/claims unchanged). `LoaderEvent::Thumb` handling in
`events.rs` routes by `thumb_wanted`: map-requested paths go to
`MapState::map_thumbs` (cap 64, LRU-ish eviction by insertion order),
others to the existing filmstrip cache (cap 320, untouched). Thumbnails are
already EXIF-oriented by the decoder (verify in plan; fix if not).

### Preferences (`src/preferences.rs`)

New keys `map_basemap` (`osm` default | `dark`) and
`map_include_subfolders` (default false), parsed with the same per-key
tolerance (bad values warn + keep default), saved asynchronously through
the existing preferences job when toggled in the map UI.

### Dependencies (`Cargo.toml`)

| Crate | Version | Notes |
|---|---|---|
| `walkers` | `=0.67.0` | egui 0.37 line; pulls reqwest+tokio transitively |
| `rstar` | `0.12` | verify MSRV ≤ 1.95 in plan |
| `jwalk` | `0.8` | parallel walk |
| `rayon` | `1` | already transitive via image likely; direct now |
| `serde` | `1`, `derive` | cache model |
| `bincode` | `2`, `serde` | cache encoding; decode uses `standard().with_limit::<128 MiB>()` |
| `bytemuck` | existing + `derive` feature | `Pod` derives |

MSRV job (1.95) in CI is the gate: any dep needing newer rustc fails CI and
the version pin gets revisited before merge. No `chrono` (civil-date math
is ~20 lines, tested).

## Error & empty-state handling

- Corrupt/truncated cache → warn, empty start, overwritten on next save.
- Unreadable directories/files during scan → counted, logged at warn once
  per root; scan continues.
- No geotagged photos → world view + `No geotagged photos in this folder`
  overlay with scanned count; heatmap/dots layers naturally empty.
- Offline tiles → walkers shows blank tiles; dots/heatmap/box-select/
  timeline all still work over the panel fill. No error UI (tile absence
  is transient by nature), widget repaint requests settle (anti-goal).
- Photos deleted under a running app: map entries go stale harmlessly;
  clicking a vanished photo routes through the existing open machinery,
  which surfaces its normal error toast. Cache entries for gone files are
  pruned lazily (dropped when their folder is rescanned and the file is
  absent — builder may implement prune-on-scan for the scanned root).
- Scanner thread panic outside per-file parse (bug): the channel closes,
  `poll_map_scan` sees disconnect, logs error, marks scan finished with an
  error toast. Never wedge the UI waiting.

## Performance notes

- Instance/point queries are per-frame only in Map mode and cached by
  viewport key; 5,000-point viewport queries and buffer uploads are
  sub-millisecond territory on the dev machine.
- Heatmap at half res with an additive pass over visible points only.
- Cache load + tree bulk-load for 5,000 entries is milliseconds; log the
  timings (`map init`, `map scan done`) so the < 100 ms acceptance is
  checkable from logs.
- Idle in Map mode must sleep like Photo mode (walkers may request
  repaints while tiles load — that terminates on its own).

## Build order (one project, green at each step)

1. **Spikes (throwaway, before committing to APIs):** (a) walkers 0.67 —
   verified from docs.rs that `Map::show` hands a `Projector`
   (`project`/`unproject`/`zoom`/`map_rect`) to its contents closure and
   `MapMemory` exposes `zoom`/`set_zoom`/`center_at`/`detached`; spike
   confirms: `HttpTiles::new(source, ctx)` source constructors for OSM +
   Carto dark (`{s}` handling), `HttpOptions` disk-cache dir + UA,
   `zoom_with_ctrl(false)` plain-wheel behavior, contents-closure paint
   order after tiles, follow/detached centering, drag behavior under
   Shift; (b) egui_wgpu `CallbackTrait` — verified in the vendored 0.37
   source that `prepare` runs before the egui pass on the frame encoder
   and our renderer submits returned buffers before the frame encoder;
   spike confirms end-to-end (Pass 1 in `prepare` → Pass 2 in `paint`
   over our DirectComposition surface), clip rect, resource persistence,
   `R16Float` additive blend on the dev DX12 adapter, and that returned
   command buffers are unnecessary (record directly on the encoder).
   Findings recorded in the plan; fallbacks: custom tile source (a),
   `Rgba16Float`/Painter heatmap (b).
2. Phase 1: cache + scanner + spatial + lazy ViewMode + walkers panel +
   dots + click hand-off.
3. Phase 2: heatmap callback + zoom crossfade + basemap switcher.
4. Phase 3: timeline + hover card/stack cycling + context menu.
5. Phase 4: box select + scoped navigation + HUD badge.
6. Docs (README controls, CHANGELOG `[Unreleased]`), full verify, commit in
   logical chunks, push; CI green (Windows, MSRV 1.95, GNU check).

## Testing

Unit tests (existing `cargo test` suite, 108 tests today):

- Mercator forward/inverse round-trip; latitude clamping; corner
  lat/lon → mercator bounds conversion (the `Projector`-fed path).
- EXIF datetime → unix: known dates (epoch, leap day 2024-02-29, year
  rollover), rejection of invalid fields mirroring `format_exif_date`.
- Cache: round-trip incl. negative entries; corrupt file → empty; wrong
  version → empty; atomic save leaves no `.tmp` behind; crafted file with
  a huge Vec length prefix (and an over-cap file size) → `Err`/empty via
  the decode limit, no abort.
- Spatial: viewport inclusion/exclusion, nearest-stack ordering
  (distance, then path tie-break for identical coordinates) + radius
  cutoff, box query, timestamp post-filtering on all three.
- Timeline: histogram edges (empty, single photo, all same timestamp,
  max lands in last bin), range clamp/min-gap/reset pure functions.
- Heatmap pure fns: `zoom_opacity` plateaus/crossfade endpoints,
  `point_radius_px` monotonic+clamped, `estimate_dmax` monotonic in count.
- Scanner: temp folder with crafted EXIF JPEGs (reuse the JPEG-building
  helpers from `rotate.rs` tests; extend with GPS tags) — geotagged found,
  non-geotagged cached negative, cache-hit second run, cancellation stops
  a large scan, corrupt file doesn't kill the scan.
- Loader: sentinel-index thumb request is never stale; map thumb routing.
- Scope logic: filtered∩nav counts (subfolder results excluded), empty
  intersection creates no scope, `navigate_by` wraps within the scope,
  folder change clears the scope and re-roots the pending map scan.

Manual/GUI verification (checklist in the plan, logged):

- Cold start: `photo presented` timestamp and `map initialized` absent
  before first `M` (zero-regression evidence).
- Folder with synthetic GPS clusters (small + 2,000-photo): log-scaling
  visibility, 60 fps pan/zoom feel, timeline drag updates, hover stack
  cycling, click hand-off orientation, box select + scope badge, context
  menu actions, offline behavior (tiles blocked), idle CPU in Map mode.
- Display scaling at 125 % and 150 %: heatmap aligns with tiles/dots
  (physical-pixel uniforms), hover/click hit-testing matches the cursor.

Code gates: `cargo fmt`, `cargo clippy --all-targets -- -D warnings`,
`cargo test`, release build — same as current CI.

## Acceptance criteria

From source spec §6, restated checkably:

- [ ] Single-photo launch performs no map/cache/scan work until `M`
      (log absence + startup timing unchanged).
- [ ] Reopening Map on a 5,000-photo cached folder: cache+index ready
      < 100 ms by the init log timings.
- [ ] Pan/zoom smooth on the dev machine with 5,000+ points (manual,
      no visible frame drops; frame query caching in place).
- [ ] Small cluster (10–20) clearly visible beside a 2,000+ cluster
      (synthetic-folder smoke).
- [ ] Timeline drags update heatmap + dots in real time.
- [ ] Clicking a dot/card opens the exact photo in Photo mode with
      correct EXIF orientation.
- [ ] Plus: idle Map mode sleeps (no perpetual repaint); context-menu and
      box-select actions work; no second exe; release zip unchanged in
      shape (one exe + LICENSE + scripts).

## Risks & mitigations

| Risk | Mitigation |
|---|---|
| walkers 0.67 API differs from expectations (source constructors, UA/cache knobs, `{s}`) | `Projector`/`MapMemory`/`Map::show` already verified against docs.rs 0.67; Phase-0 spike for the rest; custom tile source fallback |
| `egui_wgpu::CallbackTrait` interaction with DirectComposition transparent pass | `prepare`→`paint` split and our renderer's submit ordering verified in vendored egui-wgpu 0.37 source; Phase-0 spike end-to-end; `Rgba16Float` fallback; Painter heatmap as last resort (approach C) |
| Windows DPI scaling shifts heatmap (logical rect vs physical framebuffer px) | Uniforms filled in physical px via `pixels_per_point` in `prepare`; manual 125 %/150 % smoke in verification |
| Corrupt cache length prefix OOMs the decode | 128 MiB file-size pre-check + `with_limit` decode config; crafted-bytes test |
| `R16Float` blending unsupported somewhere | Backend-based format choice + spike verification; density read from `.r` either way |
| Tile server ToS/rate limits (OSM direct tile use is discouraged for apps) | Disk cache reduces repeat hits; UA identifies the app; Dark Matter (Carto) offered equally. Note in README |
| Huge folders (100k+) scan time/memory | Progress UI + cancellation; paths vec is the main cost (acceptable); cache makes reopen fast regardless |
| Dep MSRV > 1.95 breaks MSRV CI | Pin/revisit versions pre-merge; CI gate exists |
| walkers pulls tokio runtime into process | Constructed only inside lazy init; runtime lives on walkers' own threads; no startup impact |

## Explicitly left to the builder

- Exact walkers API usage per spike findings (widget construction,
  `MapMemory` accessors, tile-source templating, input suppression knobs).
- Heatmap constants (`point_radius_px`, `estimate_dmax` curves) beyond the
  stated contracts.
- Internal field layouts of `MapState`/`ScanHandle` beyond the behavior
  described; channel batching sizes (256/512 above are starting points).
- Whether box-drag pan suppression is achievable; correctness must not
  depend on it.
- Cache prune-on-rescan details for vanished files.

## Privacy note (for README)

Map mode fetches tiles from OpenStreetMap/CartoDB for the area on screen
(tile x/y/z only — no photo data leaves the machine), and shows coordinates
only back to the user. GPS EXIF never leaves the device except via the
explicit "Open in Google Maps" action the user clicks.

## Phase 0 spike findings (2026-12-12)

Verified against vendored crate sources (walkers 0.67.0, egui-wgpu 0.37.0,
bincode 2.0.1, wgpu 30.0.1) plus a throwaway compile+run spike:

- **Tile sources:** `HttpTiles::new(source, egui_ctx)` /
  `HttpTiles::with_options(source, HttpOptions, egui_ctx)` where
  `source: TileUrls + Sync + Send + 'static`; built-in
  `walkers::sources::OpenStreetMap`. No Carto built-in — custom `TileUrls`
  impl is ~15 lines (`tile_url` with `(x + y) % 4` subdomain rotation over
  `*.basemaps.cartocdn.com/dark_all/{z}/{x}/{y}.png`, `attribution` text).
  Default tile size 256 (matches spec math assumptions where still used).
- **`HttpOptions`:** `{ cache: Option<PathBuf>, user_agent:
  Option<HeaderValue>, max_parallel_downloads, tls }`. Cache is an
  http-cache CACacheManager rooted at `cache` (create the directory
  ourselves in `ensure_tiles`). **Default UA is `walkers/<version>`** (the
  walkers crate's own pkg env) — we must override with
  `HeaderValue::from_static(concat!(env!("CARGO_PKG_NAME"), "/",
  env!("CARGO_PKG_VERSION")))` → `picasa-rs/0.1.0`.
- **`Map::show(ui, FnOnce(&mut Ui, &Response, &Projector, &MapMemory))`:**
  allocates the full available rect with `Sense::click_and_drag`, handles
  gestures, builds the `Projector`, paints tile canvas first, then plugins,
  then the contents closure in a child Ui (`max_rect` = map rect). Heatmap
  callback + dots registered in the closure paint after tiles. Confirmed.
- **`Projector`:** `project(Position) -> Vec2`, `unproject(Vec2) ->
  Position`, `zoom() -> f64`, `map_rect()`, `scale_pixel_per_meter`.
  Round-trip at zoom 12 verified exactly in the spike run.
- **`Position`** is `geo_types::Point`: build with `lon_lat(lon, lat)` /
  `lat_lon(lat, lon)`, read back with `.x()` / `.y()` (there is no `.lon()`;
  `.lat()` is deprecated). `MapMemory`: `zoom()`, `set_zoom(f64) ->
  Result`, `center_at(Position)` (immediately visible via `detached()`),
  `follow_my_position()`, `animating()`.
- **Widget options defaults:** `zoom_with_ctrl = true`,
  `double_click_to_zoom = false`, drag pan = primary button. Plan uses
  `.zoom_with_ctrl(false)` for plain-wheel zoom (builder API).
- **`CallbackTrait`** (egui-wgpu 0.37): `prepare(&self, device, queue,
  screen_descriptor, &mut CommandEncoder, &mut CallbackResources) ->
  Vec<CommandBuffer>` runs before the egui pass; `paint(&self,
  PaintCallbackInfo, &mut RenderPass, &CallbackResources)` inside it.
  Registration: `egui_wgpu::Callback::new_paint_callback(rect, cb)`.
  `CallbackResources` is a `type_map::TypeMap`: `insert(v) -> Option<T>`
  (previous value), `get`/`get_mut -> Option`. Our renderer calls
  `update_buffers` (→ `prepare`) on the frame encoder before
  `begin_render_pass`, and submits returned user buffers before the frame
  encoder — Pass 1 recorded in `prepare()` therefore always precedes
  `paint()` Pass 2. Runtime visual confirmation of the full heatmap is in
  Task 10's smoke (fallback triggers there).
- **Density format choice:** `wgpu::Device::adapter_info()` exists in
  wgpu 30.0.1, so `prepare()` can select `R16Float` for `Backend::Dx12`
  and `Rgba16Float` otherwise, per the design fallback rule.
- **bincode 2:** `config::standard().with_limit::<{ N }>()` exists as a
  const-generic builder; limit applies to decode (encode with `standard()`
  — layout identical). Serde path kept for `PathBuf` (native derive
  support unverified).
- **aws-lc-rs:** walkers' default `rustls-aws-lc-rs` feature built fine on
  the dev host (cmake + nasm present). If CI runners fail on aws-lc-sys,
  fallback is `default-features = false` on walkers + a direct reqwest
  dep with the ring provider (ruling recorded at that point).
- **Runtime spike output:** `projector zoom=12 ... roundtrip=(77.594600,
  12.971600)` exact; both tile constructors and callback registration
  executed without panic.
- **Task 12 decisions (2026-12-13):** the hover card is fixed at the
  top-right of the map (user override of the near-cursor card in §4.6,
  gpspix-style preview pane) — hovering only previews; clicking the dot
  or the card opens the currently displayed photo. Wheel-over-card
  cycling is **not** claimed: `←`/`→` are the guaranteed cycling path
  (plain wheel keeps zooming the map, including over the card). Because
  the card sits far from the dots, the hover stack is kept alive while
  the pointer is over the card rect or a context menu is open, plus a
  90-rendered-frame grace after the last stack hit so the pointer can
  travel from dot to card. The grace is frame-counted, not wall-time:
  egui renders on-demand, so idle parked time (no frames) must not
  expire the hover — a wall-time version failed exactly that way in
  the Task 12 smoke.
- **Task 13 decisions (2026-12-13):** walkers' drag-pan is suppressed
  while Shift is held or a box drag is active
  (`drag_pan_buttons(egui::DragPanButtons::empty())` per frame; the
  Map widget is rebuilt every frame so this is cheap) — without it the
  map pans along with the drag and the mercator box collapses to zero
  photos. Box drags start only on the primary-press edge, so Esc
  cancelling a drag cannot restart it from the still-held button.
  The action bar sits top-center (see §4.6 amendment).
- **Map polish pass (2026-12-13):** Back to Photo button in the top bar
  (OSM Standard remains the only basemap); zoomed-timeline off-view bounds
  show edge tint + chevrons instead of flush handles, and grabbing an
  off-view edge drags that bound; hovered dot gets a cyan/amber double
  ring; completed box selections keep a geo-projected outline until
  Clear; unloaded tiles sit on a warm-grey `#E8E5DF` canvas; heatmap
  `estimate_dmax` multiplier lowered 8 → 1.5 so dense stops reach
  yellow/red while singles stay blue; hover card width follows thumbnail
  aspect at 92%+ opacity; context menu snapshots its target photo on
  right-press and shows a filename header; attribution pill reads
  `© OpenStreetMap contributors` and links to the OSM copyright page;
  tile cache cleanup (384 MiB cap, oldest-first, background thread on
  lazy map init only).
- **Marker bucketing + pinned stack pass (2026-12-13):** screen-space
  greedy bucketing (`map/markers.rs`, 12px centroid merge,
  (timestamp, path) order, cached behind the heatmap's quantized key
  plus current photo) replaces per-photo dots; singles keep dots,
  stacks draw counted badges (`99+` at ≥100). Hover/click/right-click
  all hit-test the rendered buckets. Clicking a stacked badge pins a
  virtualized 3-column thumbnail drawer (top-right, opaque, wheel-isolated,
  visible-rows-only thumb requests + 1 lookahead row against the 64-entry
  LRU); single click opens the photo; empty-map click dismisses the pin.
  Esc priority is box-cancel → menu-close (suppressed) → pin-dismiss →
  exit. Pinned indices trim against the timeline filter per frame;
  tile click sets the map scope when it holds ≥2 in-folder photos;
  Open stack / context View stack share `open_pinned_stack`.
