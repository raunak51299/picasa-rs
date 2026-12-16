# Decode-to-Fit + Embedded Thumbnails Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Browse and prefetch photos at fit-to-screen size (WIC DCT-scaled JPEG decode, software fallback) and filmstrip thumbs from embedded EXIF thumbnails, keeping a full-resolution level only for the current photo once zoomed past 1.25× fit — then measure RAM before/after.

**Architecture:** Extract the discarded Dec 15 decoder commit `91a9759` verbatim (plus the two conventional-method tweaks in the spec: scaled-decode thumbnail fallback and preview-via-`decode_fit`), transplant the fit/full loader wiring from `d6ebbdb` and only the photo-level renderer pieces from `a13dc89`/`d6ebbdb`. The v0.3.0 transparent window, preview, and backdrop-alpha path are never touched.

**Tech Stack:** Rust 2024, `image` 0.25, `kamadak-exif` 0.6, new `windows` 0.62 (WIC), existing `wgpu` 30 / egui 0.37.

**Spec:** `docs/superpowers/specs/2026-12-16-decode-to-fit-design.md`

## Global Constraints

- Base is v0.3.0 tag `50e22ae` (+ spec commit `f83a788`); GPU renderer behaviour, transparent swapchain, preview window, and UI layout stay exactly as released — no screenshot backdrop, no ICC, no UI restyle, no `walkers` change.
- Fit decode never upscales; JPEG DCT scales are ⅛/¼/½/1 only (smallest DCT size ≥ request, then Lanczos to the exact fit box).
- Any WIC/COM failure falls back to the software path silently (debug log only); the app must work identically without WIC.
- Embedded-thumbnail slice must be bounds-checked and start with JPEG SOI (`FF D8`); any doubt → fallback tier, never garbage pixels or a panic.
- Zoom threshold for the full level: `target_scale > 1.25 × fit_scale(target_angle)`, requested once per navigation (latched in `full_requested_for`).
- Fit target placeholder before the window exists: 1920×1080; real target = `Camera::fit_box()` (viewport × 0.88 / × 0.80 fractions, ≥1×1).
- New dependency only: `windows = "0.62"` with features `Win32_Foundation`, `Win32_Graphics_Imaging`, `Win32_System_Com`.
- Gates per task: `cargo test --locked`, `cargo clippy --locked --all-targets -- -D warnings`, `rustfmt --edition 2024` on touched files. Local GNU-link quirk: prepend `C:\Users\LENOVO\AppData\Local\Temp\opencode\winlibs\mingw64\bin` to PATH first (provides `dlltool.exe`).
- RAM numbers come from the Task 1 script only — same folder, same session, both builds; report idle/peak/steady for working set and private bytes, median of 3 runs.

## Review Focus

- **Corrupt or absent EXIF thumbnail** (bad offsets, non-JPEG slice): user expects a normal thumb from the scaled-decode tier, never a crash or garbage tile — pinned by the Task 2 decoder tests (slice validation + fallback).
- **EXIF orientation 5–8 photos**: display dimensions swap; fit decode and thumbs must keep framing/UVs identical to today — pinned by Task 2's `decode_fit_orientation_six_keeps_raw_pixels_and_dims` and the existing orientation tests.
- **Zoom out again after the full level attached**: view must return to the fit level with no framing pop (display dims come from source dims, not texture dims) — pinned by Task 4's level-selection test and the Task 6 zoom smoke.
- **Non-JPEG photos (PNG/TIFF/WebP/BMP) and WIC failure**: software path must produce the same fit-level framing — pinned by Task 2's non-JPEG `decode_fit` tests (WIC failure shares the fallback code path by construction).
- **Oversized/corrupt headers**: the 512 MiB per-decode ceiling and preview skip must still reject before allocation — pinned by Task 2's existing budget tests staying green.

---

### Task 1: RAM baseline harness + "before" numbers

**Files:**
- Create: `C:\Users\LENOVO\AppData\Local\Temp\opencode\ramprobe.py` (measurement script, not committed)
- Create: `C:\Users\LENOVO\AppData\Local\Temp\opencode\picasa-ram12mp\img00.jpg … img19.jpg` (generated, not committed)

**Interfaces:**
- Produces: `ramprobe.py <exe-path> <folder> <label>` printing one line: `label idle_ws=X idle_priv=Y peak_ws=… peak_priv=… end_ws=… end_priv=… (MB, 1 decimal)`. Task 6 consumes it unchanged.
- Folder contract: 20 JPEGs, 4000×3000, each with a valid EXIF APP1 containing IFD1 → 160×120 JPEG thumbnail (tags `0x0201` offset / `0x0202` length), Orientation=1 in IFD0.

- [ ] **Step 1: Write the folder generator** (inside `ramprobe.py`, `--gen` mode): PIL gradient+block image 4000×3000 → JPEG q85 bytes; 160×120 thumb JPEG bytes; build TIFF block manually (header `II*\0`, IFD0 at offset 8 with Orientation entry + next-IFD offset, IFD1 with `0x0201`/`0x0202` pointing at the thumb bytes appended after IFD1); insert as APP1 (`FFE1` + length) right after SOI. Generator self-check before writing: the IFD1 offset/length must slice exactly the thumb bytes starting `FF D8`, and PIL must reopen each finished file and report size 4000×3000.
- [ ] **Step 2: Write the sampler** (`ramprobe.py` main mode): kill any `picasa-rs.exe`; `Popen([exe, folder])`; settle 6 s sampling every 250 ms; then 19× (`keybd_event` VK_RIGHT, 450 ms apart, sampling between) to step through all photos and drive prefetch + filmstrip loads; settle 3 s. Memory via `ctypes` `GetProcessMemoryInfo` (`WorkingSetSize`, `PrivateUsage`). Report settled-after-open (median of the 6 s window), peak, and steady-at-end (median of final 3 s).
- [ ] **Step 3: Run baseline 3×** against the current release exe (`target\release\picasa-rs.exe`, v0.3.0 code):

```powershell
python C:\Users\LENOVO\AppData\Local\Temp\opencode\ramprobe.py --gen
1..3 | ForEach-Object { python C:\Users\LENOVO\AppData\Local\Temp\opencode\ramprobe.py "C:\Users\LENOVO\Desktop\ai\picasa-rs\target\release\picasa-rs.exe" "C:\Users\LENOVO\AppData\Local\Temp\opencode\picasa-ram12mp" before }
```

Expected: three sane lines (idle WS ≈230 MB class, peak higher); process exits cleanly each run (script terminates it). Record the medians — Task 6 compares against them.
- [ ] **Step 4: Commit** — nothing (script and folder live outside the repo by design).

### Task 2: Decoder — `decode_fit`, embedded thumbnails, scaled fallbacks

**Files:**
- Modify: `Cargo.toml` (add `windows` dep), `Cargo.lock` (regenerated)
- Modify: `src/loader/decoder.rs` (cherry-pick `91a9759`, then two tweaks; also take the `d6ebbdb` decoder hunks: IFD1-orientation fix + `decode_fit_orientation_six_keeps_raw_pixels_and_dims` test)

**Interfaces:**
- Produces: `pub struct DecodedFit { pub path: PathBuf, pub rgba: Vec<u8>, pub width: u32, pub height: u32, pub source_width: u32, pub source_height: u32, pub orientation: u8 }` (raw-space pixels; `width/height` = level dims, `source_*` = native dims)
- Produces: `pub fn decode_fit(path: &Path, req_w: u32, req_h: u32, cancelled: &dyn Fn() -> bool) -> Result<DecodedFit>` (display-space request, never upscales), `pub fn probe_dimensions(path: &Path) -> Option<(u32, u32)>`, `pub fn scaled_dimensions(w: u32, h: u32, req_w: u32, req_h: u32) -> (u32, u32)`
- Produces: `decode_thumbnail` tier 0 embedded (IFD1→IFD0) / tier 1 scaled `decode_fit` to 256×256 then `thumbnail_rgba` / tier 2 legacy full decode; `decode_preview` via `decode_fit` to the preview box
- Consumes: nothing from other tasks. `decode_full`, `downscale_full`, `probe_rgba_bytes`, `MAX_*` constants unchanged.

- [ ] **Step 1: Confirm extraction is clean** — `git diff --stat v0.3.0 91a9759^ -- src/loader/decoder.rs Cargo.toml` must be empty (verified during planning), and `cargo test --locked decoder::tests::decode_fit -- --list` shows no such tests yet (feature absent).
- [ ] **Step 2: Cherry-pick the decoder commit**

```bash
git cherry-pick 91a9759
```

Expected: clean apply (3 files: Cargo.toml, Cargo.lock, decoder.rs). Then apply only the decoder delta of `d6ebbdb` (orientation-override fix + orient6 test; that commit's decoder hunks contain no backdrop code):

```bash
git diff 91a9759 d6ebbdb -- src/loader/decoder.rs | git apply
```

- [ ] **Step 3: Run the decoder tests**

```powershell
$env:PATH = "C:\Users\LENOVO\AppData\Local\Temp\opencode\winlibs\mingw64\bin;" + $env:PATH
cargo test --locked decoder:: 2>&1 | Select-Object -Last 3
```

Expected: all decoder tests pass, including `decode_fit_never_upscales`, embedded-thumbnail tests, and budget tests (Review Focus lines 1, 2, 4, 5).
- [ ] **Step 4: Conventional-method tweaks, test-first.** (a) Thumbnail tier 1: replace the legacy full-decode fallback with `decode_fit(path, 256, 256, cancelled)` → build `RgbaImage` → existing `thumbnail_rgba`; legacy path remains only if `decode_fit` errors. Add/adjust a test: JPEG *without* embedded thumb still yields a ≤128-edge oriented thumb. (b) `decode_preview`: keep the `preview_exceeds_budget(probe_rgba_bytes(path))` skip, then `decode_fit(path, max_width, max_height, &|| false)` → `RgbaImage::from_raw` → `orient_rgba` (identity for orientation 1). Add a test: preview of a 64×48 orientation-6 JPEG into a 24×32 box returns 24×32 oriented.
- [ ] **Step 5: Full gate + commit**

```powershell
rustfmt --edition 2024 src\loader\decoder.rs
$env:PATH = "C:\Users\LENOVO\AppData\Local\Temp\opencode\winlibs\mingw64\bin;" + $env:PATH
cargo test --locked 2>&1 | Select-Object -Last 3
cargo clippy --locked --all-targets -- -D warnings 2>&1 | Select-Object -Last 2
git add -A; git commit -m "feat(loader): decode-to-fit with WIC scaled JPEG, embedded EXIF thumbnails"
```

Expected: full suite green (baseline 244 + new decoder tests), clippy clean. `LoaderEvent::Full` still carries `FullImage` at this point, so the tree builds only if `decode_job` is untouched — it is; `decode_fit` is exercised by its own tests + preview/thumbnail paths.

### Task 3: Camera fit box + loader fit/full job kinds

**Files:**
- Modify: `src/viewer/camera.rs` (add `fit_box`)
- Modify: `src/loader/mod.rs` (from `d6ebbdb`: `JobKind::FullRes`, `LoaderEvent::Full(DecodedFit)` + `FullRes(FullImage)`, fit-target atomics, scaled budget charging, `has_jpeg_soi`, test-literal fields)

**Interfaces:**
- Consumes: `DecodedFit`, `decode_fit`, `probe_dimensions`, `scaled_dimensions` (Task 2)
- Produces: `pub fn Camera::fit_box(&self) -> (u32, u32)` ((viewport × 0.88, × 0.80) clamped ≥1)
- Produces: `pub fn Loader::set_fit_target(&self, width: u32, height: u32)`, `pub fn Loader::request_full_res(&self, path: &Path, index: usize, priority: u8)`; `request_full` signature unchanged
- Produces: `JobKind::Full` (fit) and `JobKind::FullRes` share the staleness radius; `Shared::fit_target() -> (u32, u32)`; animation decode limit = `max(fit_target.w, fit_target.h)`

- [ ] **Step 1: Camera test first** — add a `fit_box` test next to the existing `fit_scale` tests in `camera.rs` (viewport 1920×1080 → `(1689, 864)` per 0.88/0.80 with truncation; 0×0 viewport → `(1, 1)`). Run: `cargo test --locked camera::` → FAIL (no `fit_box`).
- [ ] **Step 2: Implement `fit_box`** using the existing `FIT_WIDTH_FRACTION`/`FIT_HEIGHT_FRACTION` constants; run the camera tests → PASS.
- [ ] **Step 3: Loader transplant** — apply the `d6ebbdb` loader hunks listed above (they are backdrop-free). Update the two `Shared { … }` test literals with `fit_target_w/h: 1920/1080`. This intentionally breaks `src/app/events.rs` compilation (`LoaderEvent::Full` payload type changed) — expected red until Task 5; do not commit a red tree: land Tasks 3+4+5 edits before the Task 3 commit, or commit Task 3 together with 4–5 as one `feat(loader/app): wire decode-to-fit/full levels` commit. (Decision: single wiring commit at end of Task 5; Tasks 3–5 are one reviewable unit.)
- [ ] **Step 4: Loader tests** — `stale_radius_depends_on_job_kind` gains `FullRes` assertions (from `d6ebbdb`); the camera and loader unit tests are run green at the Task 5 gate once the crate compiles again.

### Task 4: Renderer — fit/full photo texture levels

**Files:**
- Modify: `src/renderer/mod.rs` (photo-level pieces of `a13dc89` + `d6ebbdb` only)
- Modify: `src/renderer/quad_pipeline.rs` only if `git show a13dc89 -- src/renderer/quad_pipeline.rs` contains photo bind-group hunks (backdrop-pass hunks stay out — v0.3.0 has no backdrop pass)
- Modify: `src/app/animation.rs` (`get` → `get_mut` at the two `update_photo`/`begin_animation` sites, from `d6ebbdb`)

**Interfaces:**
- Consumes: `DecodedFit`, `FullImage` (Task 2/3)
- Produces: `pub struct PhotoTexture { texture, bind_group, width: u32, height: u32, opaque: bool }` (fields per `a13dc89`); `GpuPhoto { display_width, display_height, texture_width, texture_height, uv_row0, uv_row1, uv_offset, fit: PhotoTexture, full: Option<PhotoTexture> }` with `texture_width/height` = fit-level dims
- Produces: `GpuPhoto::level(&self, use_full: bool) -> &PhotoTexture`, `GpuPhoto::opaque_level(&self, use_full: bool) -> bool`, `GpuPhoto::has_full(&self) -> bool`, `GpuPhoto::full_dimensions(&self) -> Option<(u32, u32)>`
- Produces: `Renderer::create_photo_from_fit(&self, fit: &DecodedFit) -> Result<GpuPhoto>` (display dims from `source_*` via pixel-less `FullImage` shim), `Renderer::add_full_level(&self, photo: &mut GpuPhoto, full: &FullImage) -> Result<()>`, `update_photo(&self, photo: &mut GpuPhoto, rgba: &[u8], width: u32, height: u32)`
- Produces: `PhotoDraw.use_full: bool`; draw selects `photo.level(use_full).bind_group`

- [ ] **Step 1: Level-selection test first** — port `level_selection_prefers_full_only_when_requested_and_present` (from `a13dc89`) using `select_level(&fit, &full, use_full)` on dummy payloads; run → FAIL (no such helper/types yet).
- [ ] **Step 2: Refactor `GpuPhoto`** — extract `PhotoTexture` from the current `_texture`+`bind_group` pair (keep `Drop` destroy semantics on `PhotoTexture`), add `full: None` at creation, `level`/`opaque_level`/`has_full`/`full_dimensions`. `create_photo(&FullImage)` keeps working by delegating to the same texture builder (Task 5 switches the call site; check remaining callers with grep before deleting anything).
- [ ] **Step 3: Add `create_photo_from_fit` + `add_full_level`** per the `d6ebbdb` renderer hunks, and the `update_photo` opacity line (`photo.fit.opaque = rgba_is_opaque(rgba)` — reuse `a13dc89`'s helper if the transplant needs it, nothing more).
- [ ] **Step 4: `PhotoDraw.use_full`** field + draw-site selection; fix all `PhotoDraw` construction sites (compiler finds them). Run renderer tests → PASS (Review Focus line 3's unit half).

### Task 5: App wiring — fit target, zoom trigger, events, cache accounting

**Files:**
- Modify: `src/app/mod.rs` (fit-target pushes, `full_requested_for`, `maybe_request_full_res_level`, `on_viewport_fitted` *without* backdrop recapture, `use_full` at render, latch clear on navigate; transparent-window and preview hunks of `d6ebbdb` explicitly excluded)
- Modify: `src/app/events.rs` (`Full` → `create_photo_from_fit`; new `FullRes` arm → GPU-limit guard + `add_full_level`; `error_already_resolved` gains `full_level_cached`; stale-`FullRes` unlatch; startup deferral accepts `FullRes`)
- Modify: `src/app/cache.rs` (byte accounting = fit + full via `full_dimensions()`, saturating `texture_bytes`)

**Interfaces:**
- Consumes: `fit_box` (Task 3), `set_fit_target`/`request_full_res` (Task 3), `create_photo_from_fit`/`add_full_level`/`has_full` (Task 4), `DecodedFit` events (Task 3)
- Produces: `App.full_requested_for: Option<PathBuf>`, `App::maybe_request_full_res_level(&mut self)` (called from `about_to_wait`), `App::on_viewport_fitted(&mut self)` (push fit target + `request_window()`), startup `loader.set_fit_target(fit_box)` right after `camera.set_viewport(...)`

- [ ] **Step 1: Events tests first** — update `only_the_matching_success_suppresses_an_error` to the five-arg signature (from `d6ebbdb`, including the `FullRes` cases) and `ends_startup_on_error` with `FullRes`. Run → FAIL (compile).
- [ ] **Step 2: Events implementation** — apply the `d6ebbdb` events hunks listed in Files; `FullRes` upload failure is log-only (fit photo stays; latch kept). Run events tests → PASS.
- [ ] **Step 3: `mod.rs` wiring** — apply only the fit/full hunks enumerated in Files (grep the result for `backdrop_shot`, `capture_monitor`, `set_scrim`, `with_transparent` to prove none leaked in). `previous_photo_draw` gets `use_full: false`; current-photo draw gets `use_full && photo.has_full()`.
- [ ] **Step 4: Cache accounting** — fit bytes + `full_dimensions()` bytes (0 when absent), `saturating_*` in `texture_bytes`; existing `budget_targets` tests stay green.
- [ ] **Step 5: Full gate + the single wiring commit**

```powershell
rustfmt --edition 2024 src\viewer\camera.rs src\loader\mod.rs src\renderer\mod.rs src\app\mod.rs src\app\events.rs src\app\cache.rs src\app\animation.rs
$env:PATH = "C:\Users\LENOVO\AppData\Local\Temp\opencode\winlibs\mingw64\bin;" + $env:PATH
cargo test --locked 2>&1 | Select-Object -Last 3
cargo clippy --locked --all-targets -- -D warnings 2>&1 | Select-Object -Last 2
git add -A; git commit -m "feat(app): wire decode-to-fit/full levels (fit target, zoom trigger, cache accounting)"
```

Expected: entire suite green (244 baseline + Task 2/3/5 additions), clippy clean. Also `git diff v0.3.0 --stat` sanity: no `preview.rs`, no renderer backdrop files, `with_transparent(true)` still present.

### Task 6: Release build, smoke, and "after" RAM

**Files:**
- Modify: none in repo (report only); exe at `target\release\picasa-rs.exe`

**Interfaces:**
- Consumes: `ramprobe.py` + generated folder (Task 1), rebuilt release exe
- Produces: before/after table (idle/peak/end × WS/private, medians) for the final report

- [ ] **Step 1: Release build** — `cargo build --release --locked`; confirm exe timestamp/size changed.
- [ ] **Step 2: Smoke** — launch on `picasa-ram12mp`, grab a frame (python `ImageGrab`): photo visible at correct aspect, filmstrip tiles populated (embedded thumbs — tiles appear fast, no placeholders persisting). Press ArrowRight ×2 (navigation + prefetch), then ArrowUp ×2 (zoom 1.25² = 1.56× > 1.25 threshold → full level engages), wait 2 s, grab frame: still correct aspect, no crash, no black frame. Close any pre-existing viewer first (single-instance trap).
- [ ] **Step 3: After measurement** — same command as Task 1 Step 3 with label `after`, 3 runs.
- [ ] **Step 4: Report** — table before→after (medians), retained-bytes arithmetic (9 cached photos: ~48 MB vs ~3 MB retained per 12 MP JPEG at fit, plus GPU mip-chain note), and an honest line on the untouched ~200 MB DX12 working-set floor. Note any number that did not improve.
