# GPS Density Map Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a lazy-initialized native GPS density map (`M` key) to picasa-rs — cached parallel EXIF scan, `walkers` basemap, 2-pass wgpu heatmap, timeline filter, hover stack previews, box selection, and viewer hand-off with scoped navigation.

**Architecture:** A new `src/map/` module (mod/scanner/cache/spatial/heatmap/timeline/ui) owned by `MapState` inside `App`, created only on first Photo→Map toggle. Scanning streams `GeoPhoto` batches over an mpsc channel into an `rstar` spatial index on the UI thread; rendering draws walkers tiles, then an `egui_wgpu::CallbackTrait` heatmap (Pass 1 in `prepare()`, Pass 2 in `paint()`), then egui dots/cards — all inside the existing winit/wgpu/egui loop.

**Tech Stack:** Rust 1.95 (declared MSRV), egui/egui-wgpu 0.37, wgpu 30, walkers 0.67 (pinned), rstar 0.12, jwalk 0.8, rayon 1, serde 1 + bincode 2, kamadak-exif 0.6 (existing), bytemuck 1 (existing, +derive).

**Spec:** `docs/superpowers/specs/2026-12-12-gps-density-map-design.md` (as amended by the five review fixes: prepare/paint split, `textureSample`, physical-pixel DPI uniforms + `Projector`, bincode decode limit, hover tie-break/path-casing — all folded into the spec text).

## Global Constraints

- **Zero cold-start regression:** no map object, tile runtime, cache load, or scan exists before the first `M` press; `MapState` is `Option` in `App` and constructed only in `toggle_map`.
- **Native only:** no webview; one `picasa-rs.exe`; map rendering stays inside the existing winit/wgpu/egui loop.
- Windows-only app (existing); deps must satisfy rustc 1.95 — the CI `MSRV 1.95` job is the gate.
- `walkers = "=0.67.0"` (0.68 needs egui 0.38 — incompatible with our egui 0.37).
- Cache: `%LOCALAPPDATA%\picasa-rs\gps_cache.bin`, magic `PCRSGPS1` + u32 version 1; decode via `bincode::config::standard().with_limit::<{ 128 * 1024 * 1024 }>()` after a 128 MiB file-size pre-check; atomic tmp+sync+rename save.
- Map root **follows the viewer folder** (no independent map root); navigation scope only ever contains current-folder (`Navigation`) paths; scope button counts report the in-folder intersection size.
- Heatmap: Pass 1 (additive Gaussian accumulation) in `prepare()` on the egui encoder only; Pass 2 (log ramp composite) in `paint()` only, using `textureSample` (never `textureLoad`); all shader rects in **physical pixels** (`logical × pixels_per_point`).
- Viewport/screen↔geo conversions use `walkers::Projector` from `Map::show`'s closure; no hand-rolled `256 × 2^zoom` span math in production paths.
- Never `canonicalize()` map paths (Windows verbatim `\\?\` prefixes break `Navigation`/cache key equality).
- Quality gates per task and at the end: `cargo fmt`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked`, release build.

## Review Focus

1. **Folder with zero geotagged photos** — user expects a usable map with a clear "no geotagged photos" state, not a blank broken screen. Pinned by: Task 8 empty-state status text + Phase 1 manual smoke.
2. **Corrupt or hostile `gps_cache.bin`** (huge length prefix, >128 MiB) — user expects warn + empty start; an OOM abort or hang is a failure. Pinned by: Task 3 crafted-bytes tests.
3. **Photo deleted/moved while the map is open** — stale entries must degrade to the existing error toast on click, never panic; rescan prunes. Pinned by: Task 5 negative-entry/rescan tests + Task 9 manual step.
4. **125 %/150 % display scaling and mid-session resize** — heatmap, dots, and hover hit-testing must stay aligned with tiles (physical px everywhere). Pinned by: Task 10 DPI manual smoke at non-100 % scaling.
5. **Huge/non-GPS-majority folders and mid-scan cancellation** — UI stays responsive, progress is honest, cancel stops within one batch, and reopening is fast via negative cache entries. Pinned by: Task 5 cache-hit + pre-cancelled tests, Task 8 progress status.

---

## File Structure

**Create:**
- `src/map/mod.rs` — `MapState`, scan lifecycle, `impl App` map methods, scope helpers.
- `src/map/scanner.rs` — walk + rayon header scan, `ScanMsg`, cache merge/save.
- `src/map/cache.rs` — `GeoData`/`CacheEntry`, load/save with decode limit.
- `src/map/spatial.rs` — `GeoPhoto`, `SpatialIndex` (rstar), mercator projection.
- `src/map/heatmap.rs` — `CallbackTrait` 2-pass pipeline, pure zoom/radius/dmax helpers.
- `src/map/timeline.rs` — histogram + range clamp pure logic.
- `src/map/ui.rs` — walkers panel, dots, hover card, box select, context menu, timeline dock.

**Modify:**
- `Cargo.toml` — add walkers/rstar/jwalk/rayon/serde/bincode; bytemuck `derive` feature.
- `src/main.rs` — `mod map;`
- `src/info.rs` — extract `gps_coordinates`, add `exif_datetime_to_unix`.
- `src/app/mod.rs` — `ViewMode`, `map_state`, `map_scope`, `UserEvent::MapScanWake`, `UiAction::ToggleMap`, nav accessor helpers, scope-aware `navigate_by`.
- `src/app/input.rs` — Map-mode key gate (`M`/`Esc`/arrows/`F5`), mouse suppression.
- `src/app/events.rs` — Map-mode drag/wheel suppression, map thumb routing, `FolderScanned` → map rescan hook.
- `src/app/ui.rs` — Map-mode render branch (skip photo HUD/filmstrip), HUD map button, help `M` line, scope badge.
- `src/loader/mod.rs` — `request_map_thumb` (sentinel index, never stale).
- `src/preferences.rs` — `map_basemap`, `map_include_subfolders` keys + `MapBasemap` enum.
- `src/share.rs` — `copy_text`.
- `README.md`, `CHANGELOG.md` — controls/privacy docs, `[Unreleased]` entries.

---

### Task 1: Dependencies + Phase 0 spikes

**Files:**
- Modify: `Cargo.toml`
- Modify: `docs/superpowers/specs/2026-12-12-gps-density-map-design.md` (append spike findings)
- Create-then-delete: `examples/map_spike.rs` (throwaway within this task)

**Interfaces:**
- Produces: pinned dep set; verified constructor signatures for `HttpTiles` sources, `HttpOptions`, `Map::show`/`Projector`, and the `CallbackTrait` resource API — recorded in the spec's spike-findings appendix that later tasks cite.

- [ ] **Step 1: Add dependencies**

```toml
walkers = "=0.67.0"
rstar = "0.12"
jwalk = "0.8"
rayon = "1"
serde = { version = "1", features = ["derive"] }
bincode = { version = "2", features = ["serde"] }
bytemuck = { version = "1", features = ["derive"] }  # existing line gains feature
```

Run: `cargo check --locked` (after `cargo update -w` if lockfile needs it — commit `Cargo.lock` with this task).
Expected: compiles; `cargo tree -i walkers` shows reqwest/tokio transitive.

- [ ] **Step 2: Write the throwaway compile spike** `examples/map_spike.rs` exercising, as real calls (not just types): both tile-source constructors (`sources::OpenStreetMap` and the Carto dark equivalent or `HttpSource` template), `HttpOptions` with disk-cache dir + User-Agent header, `Map::new(...).zoom_with_ctrl(false)`, `MapMemory::center_at`/`zoom`, `Projector::new(rect, &MercatorProjection, &memory, pos)` + `project`/`unproject`/`zoom`, `Callback::new_paint_callback` with a stub `CallbackTrait` whose `prepare` begins/ends a render pass on the encoder, and one `resources.get_mut::<Res>()`/`insert` round-trip (exact type_map call per vendored egui-wgpu 0.37 examples).

Run: `cargo check --example map_spike --locked`
Expected: compiles. For any call that does not exist as guessed, fix the spike to the real signature (docs.rs 0.67 / vendored source) — the corrected signature is the finding.

- [ ] **Step 3: Runtime-verify the callback ordering premise** (cheap, decisive): in the spike's `prepare`, record a 1-px clear pass into the encoder; run the spike binary with a minimal egui-winit loop only if Step 2's example already has one — otherwise defer the runtime check to Task 10's first smoke and record that deferral explicitly. Log the chosen density format decision inputs for Task 10.

- [ ] **Step 4: Record findings** — append `## Phase 0 spike findings (2026-12-12)` to the spec: exact constructors/signatures verified, `{s}` handling, `HttpOptions` fields, zoom_gesture default, density-format approach (`device.adapter_info()` availability in wgpu 30), fallback triggers for Tasks 9–10.

- [ ] **Step 5: Delete the spike, verify gates, commit**

Run: `rm examples/map_spike.rs; cargo fmt --check; cargo clippy --all-targets --locked -- -D warnings; cargo test --locked`
Expected: all green (108 existing tests unchanged).
Commit: `git add Cargo.toml Cargo.lock docs/superpowers/specs/2026-12-12-gps-density-map-design.md && git commit -m "Add map dependencies and record Phase 0 spike findings"`

### Task 2: GPS extraction + EXIF datetime → unix (`info.rs`)

**Files:**
- Modify: `src/info.rs`

**Interfaces:**
- Produces: `pub(crate) fn gps_coordinates(exif: &Exif) -> Option<(f64, f64)>` (signed lat/lon; existing validated logic lifted out of `gps_position`, which keeps refs/display/URL behavior byte-identical).
- Produces: `pub fn exif_datetime_to_unix(raw: &str) -> Option<i64>` — strict field validation mirroring `format_exif_date`, then days-from-civil (Howard Hinnant algorithm) × 86400 + h·3600 + m·60 + s. Implement a shared `parse_exif_datetime(raw) -> Option<(i32,u32,u32,u32,u32,u32)>` used by both `format_exif_date` and the new fn; `format_exif_date` output must not change.

- [ ] **Step 1: Write failing tests** in `info.rs` tests:

```rust
#[test]
fn exif_datetime_converts_to_unix_seconds() {
    assert_eq!(exif_datetime_to_unix("1970:01:01 00:00:00"), Some(0));
    assert_eq!(exif_datetime_to_unix("2024:02:29 12:00:00"), Some(1_709_208_000));
    assert_eq!(exif_datetime_to_unix("2024:13:01 00:00:00"), None);
    assert_eq!(exif_datetime_to_unix("2024:01:32 00:00:00"), None);
    assert_eq!(exif_datetime_to_unix("2024:01:01 24:00:00"), None);
    assert_eq!(exif_datetime_to_unix("2024:1:01 00:00:00"), None);
}
```

- [ ] **Step 2: Run to verify failure** — `cargo test --locked exif_datetime` → compile error (fn missing).
- [ ] **Step 3: Implement** the shared parser + civil conversion; refactor `gps_position` onto `gps_coordinates` (refs still validated in `gps_position`).
- [ ] **Step 4: Run tests** — new test passes; existing GPS/date tests (`gps_dms_is_converted_to_decimal_degrees`, `exif_dates_are_reformatted_and_validated`, `gps_coordinates_link_to_google_maps`) still pass.
- [ ] **Step 5: Commit** — `feat: extract GPS coordinates and add EXIF datetime to unix conversion`

### Task 3: Persistent cache (`src/map/cache.rs`)

**Files:**
- Create: `src/map/cache.rs`
- Modify: `src/main.rs` (`mod map;` stub with `pub mod cache;` — create `src/map/mod.rs` with just module decls in this task)

**Interfaces:**
- Produces:

```rust
pub struct GeoData { pub lat: f64, pub lon: f64, pub timestamp: i64, pub orientation: u8 } // Serialize/Deserialize, Clone, Debug, PartialEq
pub struct CacheEntry { pub path: PathBuf, pub file_size: u64, pub mtime: i64, pub geo: Option<GeoData> }
pub const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;
pub fn cache_file_path() -> Option<PathBuf>          // %LOCALAPPDATA%\picasa-rs\gps_cache.bin, fallback %APPDATA%\picasa-rs\
pub fn load_cache(path: &Path) -> HashMap<PathBuf, CacheEntry>   // any failure → warn + empty
pub fn save_cache(path: &Path, entries: &HashMap<PathBuf, CacheEntry>) -> Result<()>  // atomic tmp+sync+rename
```

- Consumes: nothing from earlier tasks.

- [ ] **Step 1: Write failing tests:** round-trip incl. a negative (`geo: None`) entry; wrong magic → empty; wrong version → empty; crafted bytes = valid header + u64 length `u64::MAX` → empty (not abort); `set_len(MAX_CACHE_BYTES + 1)` file → empty without decode; save leaves no `.tmp-*` file and reloads equal.
- [ ] **Step 2: Run** — fails (module/types missing).
- [ ] **Step 3: Implement** — header `b"PCRSGPS1"` + `u32` LE version 1; encode `bincode::serde::encode_to_vec(entries, config::standard())`; decode `bincode::serde::decode_from_slice(&bytes[12..], config::standard().with_limit::<{ 128 * 1024 * 1024 }>())`; size pre-check via metadata before reading; save mirrors `preferences::save_to` (tmp `<name>.tmp-<pid>`, `sync_all`, rename, cleanup on error).
- [ ] **Step 4: Run tests** — pass.
- [ ] **Step 5: Commit** — `feat: add GPS cache with bounded bincode decoding`

### Task 4: Spatial index + projection (`src/map/spatial.rs`)

**Files:**
- Create: `src/map/spatial.rs`

**Interfaces:**
- Produces:

```rust
pub struct GeoPhoto { pub path: PathBuf, pub lat: f64, pub lon: f64,
                      pub mercator: [f64; 2], pub timestamp: i64, pub orientation: u8 }
pub fn latlon_to_mercator(lat: f64, lon: f64) -> [f64; 2]
pub fn mercator_to_latlon(p: [f64; 2]) -> (f64, f64)
pub struct SpatialIndex { /* photos: Vec<GeoPhoto>, tree: RTree<[f64;2], u32> */ }
impl SpatialIndex {
    pub fn new() -> Self
    pub fn clear(&mut self)
    pub fn len(&self) -> usize; pub fn is_empty(&self) -> bool
    pub fn photos(&self) -> &[GeoPhoto]
    pub fn push(&mut self, photo: GeoPhoto)                 // incremental insert
    pub fn bulk_rebuild(&mut self)                          // RTree::bulk_load from photos
    pub fn query_viewport(&self, min: [f64;2], max: [f64;2], range: (i64,i64)) -> Vec<u32>
    pub fn query_nearest_stack(&self, point: [f64;2], radius: f64, range: (i64,i64)) -> Vec<u32> // sort (dist², path)
    pub fn query_box(&self, min: [f64;2], max: [f64;2], range: (i64,i64)) -> Vec<PathBuf>
}
```

- [ ] **Step 1: Write failing tests:** `latlon_to_mercator(0.0, 0.0) == [0.5, 0.5]`; lat 89° clamps (y ≥ 0); round-trip for Paris/NYC/Sydney within 1e-9; viewport includes/excludes; time-range post-filter excludes outside photos in all three queries; two co-located photos order by path in `query_nearest_stack`; radius cutoff excludes far photo; `bulk_rebuild` preserves query results.
- [ ] **Step 2: Run** — fails (types missing).
- [ ] **Step 3: Implement** — rstar envelope queries (`locate_in_envelope`/`locate_in_intersection_of` per vendored rstar 0.12 API), timestamp post-filter, distance² + `path.cmp` sort.
- [ ] **Step 4: Run tests** — pass.
- [ ] **Step 5: Commit** — `feat: add rstar spatial index and Web Mercator projection`

### Task 5: Parallel scanner (`src/map/scanner.rs`)

**Files:**
- Create: `src/map/scanner.rs`
- Test helpers: extend the cfg(test) JPEG-building helpers in `src/rotate.rs` (or a `#[cfg(test)]` helper in scanner tests) to build a minimal JPEG APP1 TIFF with IFD0 `Orientation` + GPSInfo pointer and a GPS IFD (lat/lon refs + 3-rationals), following the existing rotate-test TIFF pattern.

**Interfaces:**
- Consumes: `cache::{CacheEntry, GeoData, load_cache, save_cache}`, `spatial::GeoPhoto`, `info::gps_coordinates`, `info::exif_datetime_to_unix`, `loader::decoder::is_supported`, `UserEvent::MapScanWake`.
- Produces:

```rust
pub enum ScanMsg { Batch(Vec<GeoPhoto>), Progress { done: usize, total: usize },
                   Done { geotagged: usize, scanned: usize } }
pub struct ScanRequest { pub root: PathBuf, pub recursive: bool, pub generation: u64,
                         pub cancel: Arc<AtomicBool>, pub cache_path: Option<PathBuf>,
                         pub proxy: EventLoopProxy<UserEvent> }
pub fn spawn_scan(request: ScanRequest) -> Receiver<ScanMsg>
pub(crate) fn parse_header(path: &Path) -> Option<GeoData>  // catch_unwind inside; None = no GPS/parse failure
```

Behavior: walk first (`read_dir` or jwalk, no symlinks, no `canonicalize()`), load cache in-thread, rayon `par_iter` with per-file cancel check + cache-hit short-circuit, batches flushed per thread at 256, `Progress` on atomic-counter multiples of 512 via `proxy.send(UserEvent::MapScanWake)` after each batch, merge + atomic save on completion, silent exit (no save, channel drops) when cancelled.

- [ ] **Step 1: Write failing tests:** crafted GPS JPEG → `parse_header` returns S/W-negative lat/lon, timestamp from `DateTimeOriginal` (fallback mtime when absent), orientation clamped 1..=8; corrupt/truncated file → `None`, no panic; pre-cancelled token → scanner exits with no `Done` and writes no cache; temp folder (2 GPS + 1 non-GPS + 1 corrupt) scan → one `Done { geotagged: 2, scanned: 4 }`, cache file contains negative entries; second scan over same folder reuses cache (assert via cache file mtime/content: entries unchanged and scan completes with no parse errors logged — assert counts only).
- [ ] **Step 2: Run** — fails (module missing).
- [ ] **Step 3: Implement** per Interfaces; orientation read from the same EXIF parse as GPS (not a second file open).
- [ ] **Step 4: Run tests** — pass. Manual: none yet (no UI).
- [ ] **Step 5: Commit** — `feat: add parallel GPS EXIF scanner with cache`

### Task 6: Preferences + clipboard helpers

**Files:**
- Modify: `src/preferences.rs`, `src/share.rs`

**Interfaces:**
- Produces: `pub enum MapBasemap { Osm, Dark }` with `as_str() -> "osm"|"dark"` in `Preferences { pub map_basemap: MapBasemap, pub map_include_subfolders: bool }`, defaults Osm/false, parsed per-key tolerantly in the existing manual TOML parser (`map_basemap`, `map_include_subfolders` keys), written by `to_toml`.
- Produces: `pub fn copy_text(text: &str) -> Result<()>` in `share.rs` (arboard; `copy_path` refactored onto it, behavior unchanged).

- [ ] **Step 1: Write failing tests:** parse `map_basemap = "dark"` / `true` round-trips through `to_toml`→`parse`; malformed values (`"sepia"`, `map_include_subfolders = 3`) keep defaults without discarding other keys.
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run tests** — pass (existing preferences tests unchanged).
- [ ] **Step 5: Commit** — `feat: add map preferences and shared copy_text helper`

### Task 7: Loader map-thumbnail path

**Files:**
- Modify: `src/loader/mod.rs`, `src/app/events.rs` (thumb routing), `src/map/mod.rs` (`insert_map_thumb`)

**Interfaces:**
- Produces: `Loader::request_map_thumb(&self, path: &Path, priority: u8)` — same claim/dedup as `request_thumb` but index `usize::MAX`; `is_stale` returns `false` for `Thumb` jobs with the sentinel index.
- Produces: `MapState::insert_map_thumb(&mut self, thumbnail: Thumbnail)` — cap 64, evict oldest insertion order; `thumb_wanted: HashSet<PathBuf>` checked in `events.rs` thumb handling to route into map vs filmstrip cache (filmstrip behavior otherwise unchanged).

- [ ] **Step 1: Write failing tests:** `is_stale(usize::MAX, 0, JobKind::Thumb, None) == false`; sentinel thumb claim dedups like normal thumbs (mirror existing claim tests).
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement** + routing in the `LoaderEvent::Thumb` arm.
- [ ] **Step 4: Run tests** — pass.
- [ ] **Step 5: Commit** — `feat: add unindexed loader path for map thumbnails`

### Task 8: MapState + lazy ViewMode scaffolding + scan lifecycle

**Files:**
- Create: `src/map/mod.rs` (full)
- Modify: `src/app/mod.rs`, `src/app/input.rs`, `src/app/events.rs`, `src/app/ui.rs`, `src/renderer/mod.rs` (no — verify only; render branch lives in app)

**Interfaces:**
- Produces in `map/mod.rs`:

```rust
pub enum ViewMode { Photo, Map }                       // lives in app/mod.rs per spec; re-exported here if needed
pub struct MapState {
    pub index: SpatialIndex, pub time_range: (i64, i64),
    pub basemap: MapBasemap, pub include_subfolders: bool,
    pub hover: Option<HoverState>, pub box_drag: Option<BoxDrag>, pub box_paths: Option<Vec<PathBuf>>,
    pub map_thumbs: HashMap<PathBuf, TextureHandle>, /* + eviction order, thumb_wanted */
    pub status: MapStatus, pub pending_center: Option<(f64, f64)>,
    pub tiles: Option<HttpTiles>, /* walkers types behind this */
    scan fields… (generation, cancel, rx, root, done, total)
}
impl MapState {
    pub fn new(basemap: MapBasemap, include_subfolders: bool) -> Self   // tiles: None — no egui ctx needed (unit-testable)
    pub fn poll_scan(&mut self) -> bool                                  // drain rx; apply Batch/Progress/Done; true if changed
    pub fn start_scan(&mut self, root: PathBuf, recursive: bool, cache_path: Option<PathBuf>, proxy: EventLoopProxy<UserEvent>)
    pub fn cancel_scan(&mut self)
}
```

- Produces in `app/mod.rs`: `view_mode: ViewMode` (default Photo), `map_state: Option<MapState>`, `map_scope: Option<Vec<PathBuf>>`, `UserEvent::MapScanWake`, `UiAction::ToggleMap`, `App::toggle_map()` (lazy-creates state, logs `map initialized in X ms`, starts scan for current root; stop slideshow + close info/share on entry), `App::open_map_photo(path)` (nav hit → `set_current`+`on_current_changed`; miss → existing folder-open machinery + clear scope; always → Photo mode), `App::apply_map_filter_scope(filtered: &[PathBuf])` (scope = `scope_intersection(filtered, nav_paths)`; empty → toast, no scope; returns scope len for button labels), `App::poll_map_scan()` (called every frame; `poll_scan` + redraw-on-change), accessor helpers for `map/` (`nav_current_path`, `nav_paths`, `nav_index_of`, `loader_request_map_thumb`). `MapState` also carries `photos_generation: u64`, bumped on every index mutation (Batch/Done/clear) for the heatmap cache key.
- `handle_key`: Map-mode gate first (after delete gate): `M`/`Escape` → Photo, `Q` quits, `F5` → rescan current root; Photo-mode `M` → `toggle_map()`. `handle_primary_press`/drag/wheel in `events.rs`: suppressed in Map mode except resize-edge handling.
- Render branch: Map mode draws no photo quad and no photo HUD/filmstrip; interim panel is a plain egui panel showing status text (`map::ui::render_placeholder` — replaced in Task 9). `FolderScanned` completion: if `map_state.is_some()`, cancel + restart scan at the new root and clear `map_scope`.
- `Done` handling (in `App::poll_map_scan` after `poll_scan` reports completion): `bulk_rebuild`, time range = full photo range (or clamped retained range after re-root), then centering: if `pending_center` is armed (first entry or re-root), look up the current nav photo in the fresh index — if geotagged set `pending_center = Some((lat, lon))` for Task 9's `center_on` to consume next render, else leave the existing center; info log `map scan: N geotagged / M files in X ms`.

- [ ] **Step 1: Write failing tests:** `MapState::new` + channel-fed `poll_scan` (Batch appends, Done bulk-rebuilds + sets full time range, disconnect finishes scan without panic); `scope_intersection(filtered, nav)` pure fn (in `map/mod.rs`): intersection in nav order, subfolder paths excluded, empty → empty.
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement** per Interfaces (this is the biggest task — keep the interim panel trivial).
- [ ] **Step 4: Run tests** — pass.
- [ ] **Step 5: Manual smoke:** launch with a GPS folder → log has no `map initialized` → press `M` → log line appears, placeholder shows scan progress, `Esc` returns; cold-start `photo presented` timing visibly unchanged.
- [ ] **Step 6: Commit** — `feat: add lazy map mode scaffolding and scan lifecycle`

### Task 9: Phase 1 basemap panel + dots + hand-off (`ui.rs` core)

**Files:**
- Create: `src/map/ui.rs`
- Modify: `src/app/ui.rs` (call `map::ui::render_map` instead of placeholder), `src/map/mod.rs` (tiles lazy-build + center helpers)

**Interfaces:**
- Consumes: Task 8 `MapState`, `walkers::{Map, MapMemory, HttpTiles, HttpOptions, MercatorProjection, lon_lat}`, `Projector` from `Map::show`.
- Produces: `pub(super) fn render_map(app: &mut App, ui: &mut egui::Ui)` as `impl App` method in `map/ui.rs` (pattern follows `app/input.rs` etc.); `MapState::ensure_tiles(&mut self, ctx: &egui::Context, tiles_dir: &Path)` building `HttpTiles` from spike-verified constructors (cache dir + `picasa-rs/<version>` UA); `MapState::center_on(lat, lon)` (`memory.center_at` + stored `my_position`).
- Rendering: opaque `CentralPanel`; `Map::new(Some(tiles), memory, my_position).zoom_with_ctrl(false).show(ui, |ui, response, projector, _| …)`; inside closure: bounds from unprojected `projector.map_rect()` corners → mercator; `query_viewport`; dots via `projector.project(lon_lat(photo.lat, photo.lon))` (accent ring on current photo); hover stack from `projector.unproject(cursor)` + 12 px offset radius; click (press/release < 5 px travel, from `ui.input`) → `open_map_photo(stack[hover.index])`. Top bar: basemap pill (OSM/Dark — rebuild tiles + persist via existing async preferences-save job), `Include subfolders` checkbox (persist + rescan), status/empty-state text, OSM attribution.

- [ ] **Step 1: No new unit test possible for widget wiring** — instead pin the projector-independent logic already factored as pure fns (Tasks 4–5 cover them); add one pure test: `hover_radius_mercator(bounds, rect_width_px, 12.0)` span scaling if that helper is factored out (factor it into `spatial.rs`).
- [ ] **Step 2: Implement** per Interfaces.
- [ ] **Step 3: Gates** — fmt/clippy/test green.
- [ ] **Step 4: Manual smoke (delete/move + offline + zero-GPS cases):** GPS folder → tiles load, dots track photos at multiple zooms, pan/zoom smooth, click a dot opens that photo oriented; folder with no GPS → empty-state text, map still pans; tiles blocked (offline) → dots still drawn/clickable; rename a photo on disk while map open → click gives the normal error toast (Review Focus 3); close/reopen Map → `map scan` log shows cache-fast completion.
- [ ] **Step 5: Commit** — `feat: render walkers basemap with photo dots and hand-off`

### Task 10: GPU heatmap (`src/map/heatmap.rs`, Phase 2)

**Files:**
- Create: `src/map/heatmap.rs`
- Modify: `src/map/ui.rs` (register callback between Map widget and dots)

**Interfaces:**
- Produces:

```rust
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)] #[repr(C)]
pub struct PointInstance { pub mercator_x: f32, pub mercator_y: f32, pub weight: f32, pub _pad: f32 }
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)] #[repr(C)]
pub struct HeatmapUniforms { pub view_min: [f32;2], pub view_max: [f32;2], pub viewport_size: [f32;2],
    pub point_radius_px: f32, pub max_density: f32, pub opacity: f32,
    pub rect_min: [f32;2], pub rect_size: [f32;2], pub _pad: [f32;4] }
pub struct HeatmapPaint { pub uniforms: HeatmapUniforms, pub points: Arc<Vec<PointInstance>>,
                          pub logical_rect: egui::Rect }
impl egui_wgpu::CallbackTrait for HeatmapPaint { fn prepare(...); fn paint(...); }
pub fn zoom_opacity(zoom: f64) -> f32
pub fn point_radius_px(zoom: f64) -> f32                       // screen px, monotonic, clamped [12, 56]
pub fn estimate_dmax(visible: usize) -> f32                    // clamp(sqrt(n)*8, 8, 512)
pub fn physical_rect(rect: egui::Rect, pixels_per_point: f32) -> ([f32;2], [f32;2])
```

- `prepare()`: ensure resources (pipelines, sampler, uniform/instance buffers, density texture at physical rect/2 quantized, recreated on size change; format `R16Float` unless spike/task-1 findings dictate `Rgba16Float`); write uniforms (physical rect via `screen_descriptor.pixels_per_point`) + instance buffer; record Pass 1 on the encoder; return `vec![]`.
- `paint()`: Pass 2 only — `textureSample(density, sampler, uv)`, `uv = (position.xy − rect_min)/rect_size`, discard outside `0..=1`, log ramp, `opacity` multiply.
- UI side: build points from `query_viewport` (cache keyed by quantized bounds + time range + photo generation in `MapState`), `opacity = zoom_opacity(projector.zoom())`, skip registration entirely when opacity == 0.

- [ ] **Step 1: Write failing tests:** `zoom_opacity(10.0)==1.0`, `(14.0)` strictly between 0.25 and 1.0, `(15.0)==0.25`, `(17.0)==0.0`; `point_radius_px` monotonic non-decreasing over zoom 0..=20 and clamped; `estimate_dmax(0)==8.0` floor, `(2_000)` > `estimate_dmax(15)`; `physical_rect` at 1.5× scales min and size.
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement** per Interfaces (WGSL inline consts; sampler linear/clamp).
- [ ] **Step 4: Run tests** — pass.
- [ ] **Step 5: Manual smoke:** synthetic clusters (15-photo trip + 2,000-photo home): small cluster clearly visible (log ramp), crossfade across zoom 13→16, crisp dots ≥16, no validation errors in log (enable `RUST_LOG=debug` spot-check), **repeat at 150 % display scaling** — heatmap aligns with tiles/dots (Review Focus 4). If validation/format errors appear → apply the Task 1 fallback decision and note it in the spec appendix before continuing.
- [ ] **Step 6: Commit** — `feat: add two-pass wgpu GPS density heatmap`

### Task 11: Timeline (`src/map/timeline.rs` + dock)

**Files:**
- Create: `src/map/timeline.rs`
- Modify: `src/map/ui.rs`, `src/app/ui.rs` (bottom panel slot in Map mode)

**Interfaces:**
- Produces: `pub const HISTOGRAM_BINS: usize = 120;`
  `pub fn histogram(index: &SpatialIndex) -> (Vec<u32>, (i64, i64))` (empty → zeros + `(0,0)`; single ts → 1 s span),
  `pub fn clamp_time_range(range: (i64,i64), full: (i64,i64)) -> (i64,i64)` (clamp inside full, enforce ≥1-bin gap unless full span == 0).
- UI: `TopBottomPanel::bottom` strip (~60 px): bars via `Painter`, two handle rects (`Sense::drag`, position→timestamp linear, clamped via `clamp_time_range`), dimmed outside-range overlay, end date labels (`YYYY-MM-DD` from naive unix via days-from-civil inverse — add `format_unix_date` in `info.rs` next to the Task 2 parser, tested), **Reset**, **View filtered (N)** → `App::apply_map_filter_scope()` (Task 8 helper; N = scope size). Range changes invalidate hover stack + heatmap cache key (key already includes range).

- [ ] **Step 1: Write failing tests:** histogram binning incl. max-ts-in-last-bin, empty, single-photo; clamp: start>end corrected, out-of-full clamped, min-gap enforced, full-range reset identity; `format_unix_date(0) == "1970-01-01"`, leap day.
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement** pure fns + dock UI.
- [ ] **Step 4: Run tests** — pass.
- [ ] **Step 5: Manual smoke:** drag handles → dots/heatmap filter live; Reset restores; View filtered badge appears in Photo mode after hand-off.
- [ ] **Step 6: Commit** — `feat: add timeline histogram with draggable range filter`

### Task 12: Hover card + stack cycling + context menu

**Files:**
- Modify: `src/map/ui.rs`, `src/app/input.rs` (Map-mode arrow keys), `src/map/mod.rs` (`HoverState { stack: Vec<PathBuf>, index: usize }` already in Task 8 state)

**Interfaces:**
- Produces: hover card `egui::Area` (clamped/flipped near edges) showing oriented thumbnail via Task 7 path (`request_map_thumb` on first sight of the displayed path; `egui::Image::from_texture` sized from the texture), filename, formatted date, `1 / N` badge; `←`/`→` in the Map key gate cycle `hover.index` (clamped when stack identity changes); wheel-over-card cycling only if the Task 1/9 spike found scroll consumption without double-zoom (else arrows only — record decision in spec appendix); right-click (non-empty stack) menu Area: **Open in Google Maps** (`spawn_job` + `share::open_url`, URL from lat/lon), **Copy coordinates** (`share::copy_text(format!("{:.6},{:.6}"))`), both acting on `stack[hover.index]`.

- [ ] **Step 1: Write failing test** for the pure cycling clamp: `cycle_index(current: usize, delta: isize, len: usize) -> usize` (wrapping within stack; len 0 → 0) — factor into `map/mod.rs`.
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement** card + menu + key cycling.
- [ ] **Step 4: Run tests** — pass.
- [ ] **Step 5: Manual smoke:** burst of ≥3 co-located photos → card shows `1 / 3`, arrows cycle with stable order across frames (no jitter), wheel behavior matches recorded decision, context-menu items work, clicking card opens displayed (not nearest) photo.
- [ ] **Step 6: Commit** — `feat: add hover preview card with stack cycling and context menu`

### Task 13: Box selection + scoped navigation

**Files:**
- Modify: `src/map/ui.rs` (shift-drag + action bar), `src/app/mod.rs` (`navigate_by` scope branch), `src/app/ui.rs` (scope badge)

**Interfaces:**
- Consumes: `SpatialIndex::query_box`, Task 8 `scope_intersection`, `share::copy_text`.
- Produces: `BoxDrag { start_px: Pos2, start_mercator: [f64;2], current_px: Pos2 }` converted via the frame's `Projector` inside the `show` closure; action bar Area (above timeline): total found text, **View selection (M)** (M = ∩nav count, disabled at 0 → `apply_map_filter_scope`), **Copy paths** (all found paths, newline-joined), **Clear**; `pub(crate) fn scope_step(scope: &[PathBuf], current: &Path, delta: isize) -> Option<usize>` (pure, wrapping) used by `navigate_by`; Photo-mode HUD badge `Map filter: N photos [Clear]` clearing `map_scope`.

- [ ] **Step 1: Write failing tests:** `scope_step` wraps both directions, missing current → `None` (caller falls back to nav step), single-entry scope → same index; box query results already covered in Task 4.
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run tests** — pass.
- [ ] **Step 5: Manual smoke:** Shift-drag a region straddling a cluster → rect drawn live, counts match visible dots, View selection → Photo-mode Next/Prev stays inside scope wrapping, badge Clear restores full nav; Copy paths pastes expected paths; recursive-on selection containing subfolder photos → count reflects current-folder only, Copy paths includes all.
- [ ] **Step 6: Commit** — `feat: add box selection and scoped navigation`

### Task 14: HUD/help/docs integration

**Files:**
- Modify: `src/app/ui.rs` (HUD Map button via `UiAction::ToggleMap` in `apply_action`; help overlay `M` line), `README.md`, `CHANGELOG.md`

**Interfaces:**
- Produces: HUD button toggling `toggle_map()`; help text entry; README controls + Map section (lazy init, tile-data privacy note, cache location); CHANGELOG `[Unreleased]` entries per phase.

- [ ] **Step 1: Implement** button/action/help (no new logic — wiring only).
- [ ] **Step 2: Docs** per Interfaces.
- [ ] **Step 3: Gates** — fmt/clippy/test/release build green.
- [ ] **Step 4: Commit** — `docs: document GPS map mode and HUD/help wiring`

### Task 15: Full verification

**Files:** none (verification only; fix-forward commits allowed)

- [ ] **Step 1: Code gates:** `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked`, `cargo build --release --locked` — all clean.
- [ ] **Step 2: Acceptance pass** against spec §Acceptance criteria with a synthetic GPS folder (hand-built via extension + a few real geotagged photos if available): cold-start log check (no `map initialized` before `M`), 5,000-entry cache reopen timing from logs (< 100 ms cache+index), pan/zoom smoothness, log-scale cluster visibility, timeline live filter, click hand-off orientation, idle-CPU spot check in Map mode (task manager / log timestamps — no perpetual repaint), 150 % scaling alignment recheck.
- [ ] **Step 3: Push + CI:** commit any fixes, `git push origin main`, watch CI (Windows, MSRV 1.95, GNU check) to green — MSRV failures get dep pin adjustments in a fix commit.
- [ ] **Step 4: Final commit** — `chore: complete GPS density map verification` (only if fix-forwards were needed; otherwise no commit).

---

## Self-Review Notes (writing-plans checklist)

- **Spec coverage:** §4.1 lazy init/trigger/center → Tasks 8–9; §4.2 scanner+cache (negative entries dev. 2, seekable reads dev. 1) → Tasks 3, 5; §4.3 spatial (Projector-fed bounds per fix 3) → Task 4 + Task 9; §4.4 heatmap (prepare/paint split + `textureSample` + DPI per fixes 1–3) → Task 10; §4.5 timeline → Task 11; §4.6 UI/hover/box/context/hand-off/scoped nav → Tasks 9, 12, 13; §5 phased order → Tasks 8–13 (Phase 0 spike folded into Task 1); §6 acceptance → Task 15. Deviations 3–6 (full-window panel, recursive-off default, persisted prefs, follows-viewer root) → Tasks 6, 8, 9, 13.
- **Review Focus:** each of the 5 lines maps to a named test/smoke in Tasks 3, 5, 8, 9, 10.
- **Type consistency:** `GeoPhoto`/`SpatialIndex` (Task 4) consumed identically in Tasks 5, 8, 9, 11; `ScanMsg` (5) consumed in 8; `MapBasemap` (6) consumed in 8–9; `request_map_thumb` (7) consumed in 12; heatmap uniform field names consistent between Task 10 and the spec.
- **Proportion:** plan length is comparable to the spec; code blocks are tests/signatures only, bodies left to the implementer where the spec pins behavior.
