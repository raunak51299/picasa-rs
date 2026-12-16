# Decode-to-fit + embedded filmstrip thumbnails — design

Date: 2026-12-16. Base: v0.3.0 tag (`50e22ae`) on `main`, clean tree.

## Intent

Cut retained RAM without touching the released GPU renderer behaviour,
transparent backdrop, or UI. Today every main photo is decoded at full
resolution (`decode_full`) and retained as a full-size RGBA buffer +
GPU texture (mip chain), and every filmstrip thumbnail transiently
full-decodes its photo just to shrink it to a 128px edge.

## Goals / non-goals

Goals:
- Main photos browse/prefetch at fit-to-screen size; a 12 MP JPEG
  retains a ~1000×750-class level (~3 MB) instead of ~48 MB.
- Filmstrip thumbs come from the camera-embedded EXIF thumbnail when
  present (~160×120 JPEG, ~77 KB decoded), with today's full-decode
  thumbnail as fallback.
- Zooming past fit still reaches native resolution (user choice:
  fit + full-on-zoom).
- Measure RAM before/after with one scripted, repeatable session.

Non-goals: screenshot backdrop or opaque-swapchain changes, ICC
conversion, UI restyles, `walkers` replacement, CPU renderer. The
transparent v0.3.0 window/preview path stays byte-for-byte behaviourally
identical.

## Approaches considered

- **A. Extract the discarded Dec 15 decoder work + minimal fit/full
  wiring (chosen).** Reuse commit `91a9759` (decoder, verbatim) and the
  loader/camera/cache/animation pieces of `d6ebbdb`, plus only the
  photo-level pieces of the renderer from `a13dc89`/`d6ebbdb`. Proven
  code with tests; cost is the `windows` crate dep (WIC) and more
  wiring than B.
- **B. Fit-only single level.** Same decoder, no full-res level ever.
  Lowest RAM, simplest; 100% zoom upscales the fit texture (soft).
  Rejected by user in favour of A.
- **C. No WIC:** full-decode with the `image` crate, Lanczos-resize to
  fit for retention, embedded thumbs. No new dep, but transient
  full-size buffers per worker remain, so browse peak RAM barely moves.
  Rejected.

## Conventional-methods mapping

The techniques are the standard ones other viewers use; nothing here
is invented for this codebase:

- **DCT-domain scaled JPEG decode** at ⅛/¼/½/1 (libjpeg's
  `scale_num/scale_denom` convention, used by browsers, IrfanView,
  GIMP). On Windows the same technique is exposed by WIC
  (`IWICBitmapSourceTransform`), which is what we call, with a
  software fallback. Non-JPEG formats have no DCT domain, so they
  decode then resize (the only option those formats offer).
- **Embedded-first thumbnails:** EXIF IFD1 thumbnail when present
  (glycin/Loupe, Eye of GNOME, digiKam), otherwise a scaled decode
  directly to thumbnail size — never a full decode just to shrink.
- **Progressive refinement:** fit-size level first, full-resolution
  level on zoom (Loupe/glycin, Picasa). The startup preview is also
  just a scaled decode to screen size.
- Explicitly *not* used: the shell thumbnail cache (incurs Explorer
  cache semantics and extra processes), ICC conversion and banded
  resampling (from the discarded `d280663`; unneeded here), and any
  custom JPEG parsing beyond reading the EXIF thumbnail slice.

## Design (approach A)

### Decoder (`src/loader/decoder.rs`, from `91a9759` + `d6ebbdb` fix)

- `decode_fit(path, req_w, req_h, cancelled) -> DecodedFit`: raw-space
  RGBA at the largest DCT scale not below the request (JPEG via WIC
  `IWICBitmapSourceTransform` ½/¼/⅛ scaling, then Lanczos to the exact
  fit box); any WIC/COM failure falls back to software decode + Lanczos
  resize. Never upscales. Carries `source_width/height` (native dims)
  and EXIF `orientation` so camera framing/UVs match the native image.
  Per-thread COM (MTA) apartment, `CoUninitialize` on thread exit.
- Helpers: `fit_dimensions_within`, `oriented_dimensions`,
  `scaled_dimensions` (decode-memory budget heuristic),
  `probe_dimensions`.
- `decode_thumbnail`: tier 0 tries the embedded IFD1 (then IFD0) JPEG
  slice — bounds-checked, must start at a JPEG SOI — decoded and
  thumbnailed to the 128px edge, oriented on CPU. IFD1's own
  Orientation overrides only when the slice came from the thumbnail
  IFD (the `d6ebbdb` fix). Any failure → tier 1: a scaled decode
  (`decode_fit` to a small multiple of the 128px edge, so
  DCT-quantised sizes still cover the thumb) then `thumbnail_rgba`;
  only if that also fails, today's full-decode-then-thumbnail path.
- `decode_preview`: routed through `decode_fit` to the preview box
  (JPEGs then avoid the full-size transient at startup too), then
  oriented on CPU as today. The oversize skip budget keeps using the
  header probe.
- `decode_full` unchanged (still the full-res level source, capped at
  the GPU texture limit by callers).

### Loader (`src/loader/mod.rs`, from `d6ebbdb`)

- `JobKind::Full` now yields `LoaderEvent::Full(DecodedFit)`;
  new `JobKind::FullRes` → `LoaderEvent::FullRes(FullImage)` via
  `decode_full`. Distinct kind so zoom requests don't dedup against
  in-flight fit jobs. `FullRes` shares `Full`'s staleness radius.
- Fit target: `fit_target_w/h` atomics, placeholder 1920×1080 until
  the window/viewport exists; `set_fit_target(w,h)` (physical px).
  Workers read it at job start; late resizes only affect later jobs.
- Decode-budget charging: JPEG fit jobs charge the scaled-size
  estimate; everything else charges the full header probe (their
  transient really is full-size).
- Animation jobs decode to `max(fit_target)` instead of the texture
  limit (animations play in the fit slot).

### Renderer (`src/renderer/mod.rs`, photo-level pieces only)

- `GpuPhoto` gains explicit levels: `fit: PhotoTexture` (texture,
  bind group, dims, opaque) plus `full: Option<PhotoTexture>`;
  `level(use_full)`, `has_full()`, `full_dimensions()`.
- `create_photo_from_fit(&DecodedFit)`: fit texture at level dims;
  `display_*` from *source* dims via a pixel-less `FullImage` shim
  (UV transform depends only on orientation) so framing never pops
  when the full level attaches.
- `add_full_level(&mut GpuPhoto, &FullImage)` uploads the full level
  alongside. `update_photo` becomes `&mut` (opacity bookkeeping for
  animation frames). `PhotoDraw.use_full` selects the level at draw.
- Explicitly excluded: all backdrop/screenshot/opaque-swapchain parts
  of `a13dc89`/`d6ebbdb`. `Renderer::new`, `set_backdrop_alpha`, the
  transparent window, and the preview stay as released.

### App wiring

- `Camera::fit_box()` = viewport × (fit width/height fractions),
  clamped ≥1×1 — the decode target pushed to the loader at startup
  (after `set_viewport`) and on resize/scale-factor changes
  (`on_viewport_fitted`: push fit target + `request_window()` only;
  no backdrop recapture).
- Zoom trigger: `maybe_request_full_res_level()` from
  `about_to_wait` — when `target_scale > 1.25 × fit_scale(angle)` and
  the current photo has a fit level but no full level, request
  `FullRes` once; latched in `full_requested_for` until navigation
  (cleared in the navigate reset; a stale `FullRes` unlatches).
- Render: `use_full = zoomed-past-1.25× && photo.has_full()`;
  the outgoing-photo draw always uses its fit level.
- Events: `Full` → `create_photo_from_fit`; `FullRes` → guard against
  the real GPU limit (`downscale_full`) then `add_full_level`
  (fit stays on screen if upload fails); `error_already_resolved`
  gains the full-level flag; startup deferral also accepts `FullRes`.
- Cache: byte accounting sums fit + full texture bytes (saturating);
  radius/budget policy unchanged.

### Dependencies

`windows = 0.62` (features `Win32_Foundation`,
`Win32_Graphics_Imaging`, `Win32_System_Com`) alongside existing
`windows-sys 0.61`. WIC is OS-built-in; failure anywhere falls back to
the software path, so the dep is an optimisation, never a requirement.

## RAM measurement (before/after)

One generated folder: 20 JPEGs at 4000×3000 with a hand-built EXIF
IFD1 thumbnail (160×120). One python script, run 3× per build,
median reported:

1. Kill any running `picasa-rs.exe` (single-instance trap), cold-launch
   on the folder, settle 6 s.
2. Sample working set + private bytes every 250 ms while pressing
   Right through all 20 photos (drives prefetch ±3 and filmstrip
   thumb loads), then settle 3 s.
3. Report: settled-after-open, peak during browse, steady-at-end.
   "Before" = current v0.3.0 release exe; "after" = rebuilt exe.

Expectation set in advance: ~200 MB of the ~230 MB working-set floor
is DX12 driver/UMD load and will not move; the saving shows in
private bytes and in the browse peak (retained levels drop from
~48 MB/photo to ~3 MB/photo for JPEGs; thumb transients from ~48 MB
to ~0.1 MB each). Retained-bytes arithmetic (cache radius 4 + prefetch)
is reported alongside the sampled numbers.

## Verification

- `cargo test --locked` (new decoder/loader/events tests ride along
  with the extracted code; baseline 209…244 tests must stay green),
  `cargo clippy --locked --all-targets -- -D warnings`, `rustfmt`.
  Local GNU-link quirk: prepend
  `%TEMP%\opencode\winlibs\mingw64\bin` to PATH for `dlltool`.
- Release build + smoke: launch on the generated folder, step through
  photos, scroll the filmstrip, zoom past 1.25× (full level engages),
  confirm first frames render (screenshot grab).
- RAM script before/after as above; report actual numbers, including
  where they disappoint.

## Risks / builder calls

- Fit placeholder (1920×1080) may decode the first photo(s) at a
  slightly-off size before the real fit box lands; cached levels keep
  their size until evicted (documented behaviour of the original work).
- WIC scaled sizes are DCT-quantised; the Lanczos exact-fit step after
  the WIC decode covers the gap (bounded upscale ≤2× per axis).
- Animation limit switches from texture-limit to fit-target max:
  playoff retained RAM drops; slight quality cap on huge animations.
- HTTP of effort: mostly mechanical extraction; the only genuinely new
  code is the measurement folder/script and any conflict resolution
  where `a13dc89` mixed backdrop into the renderer.
