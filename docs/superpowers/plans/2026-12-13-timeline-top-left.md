# Timeline Top-Left Panel Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move the map timeline histogram from the bottom dock into a floating top-left panel (gpspix-style) where the mouse wheel zooms the histogram axis around the cursor and green slider handles on the axis select the date range.

**Architecture:** Two ranges instead of one: the axis window (`timeline_view`, new) that the histogram re-bins over, and the existing selection (`time_range`) that filters dots/heatmap. Wheel over the panel zooms only the axis; dragging handles changes only the selection; dragging the histogram background pans the axis. Pure axis math lives in `src/map/timeline.rs`; the floating panel replaces the bottom dock in `src/map/ui.rs`.

**Tech Stack:** Rust, egui 0.37 (`egui::Area`, `smooth_scroll_delta`), walkers 0.67.

**Spec:** `docs/superpowers/specs/2026-12-13-timeline-top-left-design.md`

## Global Constraints

- Quality gates per task: `cargo fmt`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked`, `cargo build --release --locked`.
- One-bin minimum selection gap (`clamp_time_range`) is preserved for handle drags.
- Wheel over the panel must never zoom the map; wheel over the map must still zoom the map.
- Work inline on `main` (established workflow for this feature; user approved building).

## Review Focus

- Wheel over panel also zooms map (walkers consuming scroll first) — pinned by Task 2 GUI smoke: panel wheel changes axis dates only, map framing unchanged; map wheel still zooms.
- Selection handles off-panel after axis zoom-in past them — Task 2 smoke: drag the visible handle to set selection, Reset brings both handles back.
- New scan with a different full range leaving `timeline_view`/`time_range` outside it — pinned by Task 2 unit test `finish_scan_clamps_ranges_into_full_range` (via `poll_scan` Done pattern) and Task 1 degenerate-range test.
- Huge/trackpad-fling scroll delta causing overflow or span collapse below 1 s — Task 1 test: `wheel_factor` finite for ±10000, `zoom_axis` span ≥ 1 and inside full.
- Axis window with no photos in it (empty stretch of history) — Task 1 test: `histogram_range` over an empty window returns all-zero bins, `zoom_axis`/`pan_axis` still behave.

---

### Task 1: Pure axis-window logic in `timeline.rs`

**Files:**
- Modify: `src/map/timeline.rs` (whole file is 203 lines; change `histogram`, `TimelineCache`, `timeline_data`; delete `zoom_time_range`; add `histogram_range`, `zoom_axis`, `pan_axis`, `wheel_factor`, `TimelineDrag`)
- Test: unit tests in same file

**Interfaces:**
- Consumes: existing `SpatialIndex::photos()`, `HISTOGRAM_BINS = 120`, `clamp_time_range` (unchanged).
- Produces:
  - `pub fn histogram_range(index: &SpatialIndex, lo: i64, hi: i64) -> Vec<u32>` — 120 bins over `[lo, hi]`; `lo >= hi` → all zero except photos exactly at `lo == hi` go to bin 0 (reuse existing span<=0 path).
  - `pub fn zoom_axis(view: (i64, i64), full: (i64, i64), center_ts: i64, factor: f64) -> (i64, i64)` — cursor-anchored: clamp center into view, keep its fractional position, new span = `span * factor` clamped to `[1, full_span]`, shift result inside `full`; swapped/degenerate inputs normalized via existing clamp spirit (degenerate full returned as-is).
  - `pub fn pan_axis(view: (i64, i64), full: (i64, i64), delta: i64) -> (i64, i64)` — shift window by `delta`, clamped inside `full`; span ≥ full span → `full`.
  - `pub fn wheel_factor(delta_y: f32) -> f64` — `(-delta_y as f64 * 0.005).exp()` (one egui wheel notch ≈ 100 units → ≈0.61× per notch; sign: wheel up/away = negative delta_y in egui = zoom in).
  - `pub enum TimelineDrag { Start, End, Pan { grab_ts: i64 } }`
  - `TimelineCache = (u64, (i64, i64), Arc<Vec<u32>>, (i64, i64))` = (generation, view, bins, full).
  - `MapState::timeline_data(&mut self, view: (i64, i64)) -> (Arc<Vec<u32>>, (i64, i64))` — cache keyed by generation + view; rebuilt via `histogram_range`, full range recomputed by the existing fold.
  - `histogram(index)` kept as `histogram_range(index, full.0, full.1)` wrapper returning `(bins, full)` for existing tests/callers.

- [ ] **Step 1: Write failing tests** for `zoom_axis` (center 600 of `(0,1200)` factor 0.5 → `(300,900)`; factor 100 → full; factor 0.0001 → span ≥1 inside full; center outside view clamps), `pan_axis` (`(0,300)` delta -50 → `(0,300)`; delta 2000 → `(900,1200)`; view=full stays full), `wheel_factor` (`0→1.0`, `100→≈0.6065`, `-100→≈1.6487`, `±10000` finite), `histogram_range` (window `(120,240)` over ts `[0,60,119,120,240]` sums to 2), and delete the obsolete `zoom_time_range_narrows_to_center_half` test.

- [ ] **Step 2: Run** `cargo test --locked timeline` → FAIL (functions missing).

- [ ] **Step 3: Implement** the five functions + enum + cache change in `src/map/timeline.rs`; delete `zoom_time_range`. Update the module doc comment ("dock" → "panel").

- [ ] **Step 4: Run** `cargo test --locked timeline` → PASS; `cargo clippy --all-targets --locked -- -D warnings` → clean for this file (note: `timeline_data` signature change will break `ui.rs` callers until Task 2 — do Task 2 in the same working session before the clippy gate; run only tests here, full gates at Task 2 end).

### Task 2: Top-left panel widget, state, map integration

**Files:**
- Modify: `src/map/mod.rs` — add `timeline_view: (i64, i64)` field + init `(0, 0)`; replace `timeline_handle: Option<bool>` with `timeline_drag: Option<crate::map::timeline::TimelineDrag>`; `finish_scan` clamps `timeline_view` like `time_range`; add unit test.
- Modify: `src/map/ui.rs` — remove `egui::Panel::bottom` dock; add `render_timeline_panel(&mut self, ctx)` as a Foreground `egui::Area` anchored `LEFT_TOP` offset `(10, 38)`, width `min(400, viewport.width - 20)`; call it **before** `render_map` inside `build_map_area`'s frame so wheel consumption precedes the walkers widget; attribution anchor `-72` → `-8`.

**Interfaces:**
- Consumes: Task 1's `timeline_data(view)`, `zoom_axis`, `pan_axis`, `wheel_factor`, `TimelineDrag`, `histogram_range`-backed bins; existing `clamp_time_range`, `format_unix_date`, `scope_intersection`, `apply_map_filter_scope`.
- Produces: panel layout (fixed heights so the consumed-hover rect is exact):
  - Histogram widget `allocate_exact_size(vec2(w, 44), Sense::drag())`: bars over current `timeline_view` bins, dimmed outside `time_range`; axis line along the rect bottom; tick marks (7 ticks, no labels); green handle pills (6×14) on the axis at clamped selection positions.
  - Below: row with axis-window end dates (`format_unix_date(view.0)` left, `view.1` right).
  - Status row: `"<sel0>..<sel1> · <scope_count> shown"`.
  - Buttons row: `Reset` (view = selection = full), `View filtered (<scope_count>)` (unchanged behavior).
  - Drag start: pointer within 8 px of a handle x → `Start`/`End` (nearer wins); else `Pan { grab_ts }`.
  - Drag: `Start`/`End` → `clamp_time_range(candidate, full)`; `Pan` → `pan_axis(view, full, grab_ts - current_ts)` (window content follows the pointer: dragging right moves the window to earlier times). Sign corrected after GUI smoke B2 showed the opposite drift; verified by re-smoke.
  - Wheel: if `ui.rect_contains_pointer(ui.min_rect())` (whole panel) and `smooth_scroll_delta.y != 0`: `take` the delta, `timeline_view = zoom_axis(view, full, ts_at_pointer, wheel_factor(delta.y))`, clear hover. Pointer position from the histogram response `hover_pos()` if inside, else panel rect center x mapped through view — simplest: only zoom when pointer is over the histogram rect (labels/buttons strip is 3 px of dead zone, acceptable; decide in smoke if it annoys).

- [ ] **Step 1: Write failing test** `poll_scan_clamps_timeline_view_into_full_range` in `mod.rs` tests (seed `state.timeline_view = (0, 10_000)`, `state.time_range = (0, 10_000)`, drive Batch+Done with ts 100/300 like the existing `poll_scan_applies_batches_then_done_sets_full_range`, assert both ranges == `(100, 300)`).

- [ ] **Step 2: Run** `cargo test --locked poll_scan` → FAIL (field missing).

- [ ] **Step 3: Implement** mod.rs fields/clamp + ui.rs panel per Interfaces above. Remove `timeline_button` Zoom usage (keep helper for Reset/View filtered).

- [ ] **Step 4: Gates:** `cargo fmt && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked && cargo build --release --locked` → all clean (expect ~145 passed: −1 zoom test +1 clamp test net... recount in smoke log).

- [ ] **Step 5: GUI smoke** (`%TEMP%\picasa-timeline-smoke`, 60 monthly photos, release exe, screenshot-measured coordinates — previous session measured Reset≈(1600,1049) for the *old dock*; re-measure panel coordinates from a fresh screenshot first):
  - Open map, screenshot: panel top-left below status strip, no bottom dock, attribution bottom-right clear.
  - Wheel up ×3 over histogram → axis end-dates narrow around cursor, bars re-bin, map framing unchanged.
  - Wheel over map center → map zooms (framing changes), axis unchanged.
  - Drag a green handle → selection dates + shown count change.
  - Drag histogram background left/right → axis window pans, dates shift, clamped at full edge.
  - Reset → full dates + count 60. View filtered (60) click → still scopes (photo mode badge/next-step behavior unchanged, spot-check only).

- [ ] **Step 6: Commit** spec + plan + `src/map/timeline.rs` + `src/map/mod.rs` + `src/map/ui.rs`:
  `feat: move timeline histogram to top-left panel with wheel axis zoom` with body noting two-range model and smoke results. Update SDD ledger (`.superpowers/sdd/gps-density-map/progress.md`, append via `Add-Content -Encoding ascii`).

---

## Self-review

- Spec coverage: top-left placement ✓ (Task 2), wheel axis zoom ✓ (Tasks 1–2), slider handles on axis ✓, pan-by-background ✓, Reset/View filtered in panel ✓, dock removal + attribution fix ✓, degenerate/empty handling ✓ (Task 1 tests + panel-only-if-span>0 in Task 2 step 3 — implementer: skip rendering panel entirely when `full.1 <= full.0`; empty-folder center message already exists), non-goals untouched ✓.
- Type consistency: `timeline_data` new signature used identically in Task 2; `TimelineDrag` variants `Start/End/Pan{grab_ts}` consistent across tasks; cache tuple order `(gen, view, bins, full)` defined once in Task 1.
- Step scan: every step has one checkable outcome; Task 2 step 3 carries the widget layout constants because coordinates cannot be derived from signatures alone.
- Proportion: plan ≈ spec length; code bodies only where algorithms are pinned (none transcribed wholesale).
