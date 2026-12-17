# Settings expansion plan

Goal: add nine user-selected settings features on top of the Settings
panel (`bcb559a` + Reset button `3df9c85`), executed by subagents
sequentially on branch `feat/settings-expansion`.

## Global constraints

- Defaults preserve current behavior exactly: `show_filmstrip=true`,
  `hud_fade_secs=3`, `start_windowed=false`, `wheel_zoom_speed=1.0`,
  `windowed_backdrop="dimmed"`, `filmstrip_thumb_scale=1.0`.
- New TOML keys are snake_case; unknown keys stay ignored; out-of-range
  values clamp (never reject the whole file).
- Persist via the existing async preference save; sliders save on drag
  release, checkboxes immediately.
- No new dependencies. No loader/photo-decoder changes. GPU
  responsiveness above all.
- Existing 232-test suite stays green; add unit tests for preference
  parse/serialize/clamp.
- Build quirk (Windows PowerShell): prefix PATH with
  `C:\Users\LENOVO\AppData\Local\Temp\opencode\winlibs\mingw64\bin;`
  before cargo commands (provides `dlltool.exe`).
- Commits land on `feat/settings-expansion`; controller merges to local
  `main` at the end. No push without the user.

## Task 1 — core preference plumbing

Files: `src/preferences.rs`, `src/app/mod.rs`, `src/app/input.rs`,
`src/renderer/mod.rs`.

- `preferences.rs`: add fields `show_filmstrip: bool` (key
  `show_filmstrip`, default true), `hud_fade_secs: u32` (key
  `hud_fade_secs`, default 3, clamp 1..=10), `start_windowed: bool`
  (key `start_windowed`, default false), `wheel_zoom_speed: f32` (key
  `wheel_zoom_speed`, default 1.0, clamp 0.25..=3.0),
  `windowed_backdrop: WindowedBackdrop` (key `windowed_backdrop`,
  values `"dimmed"|"black"|"white"`, unknown → `Dimmed`),
  `filmstrip_thumb_scale: f32` (key `filmstrip_thumb_scale`, default
  1.0, clamp 0.75..=1.75). Parse + serialize + tests (round-trip,
  clamps, unknown backdrop value).
- `WindowedBackdrop` enum in `preferences.rs`: `Clone, Copy, Debug,
  PartialEq, Eq`, `Dimmed` default, `as_str()` for serialization.
- `mod.rs`: `App.hud_fade: Duration` from prefs; replace `HUD_IDLE`
  constant usage in `hud_target` (remove const if dead).
  `startup_windowed_applied: bool` field; in `render()` after the
  first photo is presented, if `preferences.start_windowed` and not
  applied and `camera.has_image()`, call `switch_to_windowed()` and
  set the flag.
- `renderer/mod.rs`: `solid_backdrop: Option<wgpu::Color>` field +
  `set_solid_backdrop(Option<wgpu::Color>)`; frame clear uses the
  solid color when set (even when `transparent` is false), else the
  existing alpha clear.
- `mod.rs` helper `apply_windowed_backdrop(&mut self)`: sets renderer
  solid per current mode/style — windowed+Black → opaque black,
  windowed+White → opaque white, otherwise `None` (dimmed scrim).
  Call from `switch_to_windowed` (after fullscreen=None) and
  `switch_to_fullscreen` (clears solid, restores scrim alpha).
- `input.rs`: wheel zoom multiplies the line delta by
  `preferences.wheel_zoom_speed` (default 1.0 = unchanged). Update the
  `ResetPreferences` arm to also sync `hud_fade` and re-apply the
  backdrop helper for the current mode (defaults flow from
  `Preferences::default()` automatically).

## Task 2 — settings UI controls + filmstrip consumption

Files: `src/app/ui.rs`, `src/app/input.rs`, `src/app/filmstrip.rs`
(only if needed for the scale API).

- Preferences tab: checkbox "Show filmstrip"; slider "HUD fade-out
  (seconds)" 1..=10 (mutate prefs + `App.hud_fade` on change, save on
  drag release); checkbox "Start in windowed mode" + help note
  "(applies next launch)"; slider "Wheel zoom speed" 0.25..=3.0
  formatted `x.xx×` (mutate on change, save on release).
- Appearance tab: segmented buttons "Windowed backdrop:" —
  Dimmed desktop / Solid black / Solid white → new
  `UiAction::SetWindowedBackdrop(WindowedBackdrop)` (handler sets
  pref, calls `apply_windowed_backdrop`, saves async). Slider
  "Filmstrip size" 75..=175% (mutate `filmstrip_thumb_scale` on
  change, save on release).
- Filmstrip draw gated on `preferences.show_filmstrip`.
- Thumbnail size: scale tile/spacing/stride by
  `filmstrip_thumb_scale` everywhere filmstrip layout is computed
  (`filmstrip_width`, visible range, scroll-to-current offsets,
  tile image rects). Keep `filmstrip.rs` API coherent; update its
  tests for any signature change.

## Task 3 — About extras: Controls page, storage, system info

Files: `src/app/ui.rs`, `src/app/mod.rs`, `src/app/input.rs`,
`src/renderer/mod.rs`, maybe `src/map/mod.rs` path helpers.

- Add `SettingsTab::Controls` (tab row: Preferences / Appearance /
  Controls / About). Controls page: scrollable grouped shortcuts
  list sourced from README's Controls tables (Browse / Zoom & pan /
  Panels & actions / Slideshow & window / Map essentials).
- About tab additions:
  - System info: GPU name (store `adapter.get_info().name` in
    Renderer at creation + getter; App reads via `self.renderer`),
    config folder path (`preferences::config_path`, make
    `pub(crate)` if needed) shown truncated, "Open config folder"
    button → `UiAction::OpenConfigFolder` (Explorer on the folder,
    following the existing reveal pattern).
  - Storage: GPS cache file size + map tiles total size/count,
    computed when the panel opens (cache in an App field, refresh on
    open and after clears — not every frame). "Clear GPS cache" and
    "Clear map tiles" buttons → actions that delete and toast
    ("GPS cache cleared" / "Map tiles cleared (N MB freed)").

## Verification (controller)

After all tasks: full suite + clippy, live probes (filmstrip toggle,
HUD fade timing is code-level, start-windowed launch, wheel speed is
code-level, backdrop styles screenshot, thumb-size screenshot,
shortcuts/storage/system-info screenshots, clear-cache buttons),
then merge branch to local `main`.
