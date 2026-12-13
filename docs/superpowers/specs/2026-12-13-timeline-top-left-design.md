# Timeline histogram: top-left panel with axis wheel-zoom (revision of Task 11)

Date: 2026-12-13. Approved by user (axis-only wheel zoom; build approved).

## Why

The Task 11 bottom dock does not match gpspix, the reference the user cited:
in gpspix the time-scale/histogram floats at the **top-left** of the map,
below the scale bar, with slider handles on the axis. The user also wants
mouse-wheel zoom on the timeline (the previous gpspix-inspired Zoom button
only shrank the *selection* to its central half, with no cursor anchoring
and no finer histogram detail).

## Approaches considered

- **A. Axis-only zoom (chosen).** Two ranges: the axis window (what span
  of history the histogram displays) and the selection (existing
  `time_range`, what filters dots/heatmap). Wheel over the panel rescales
  the axis window around the cursor; selection unchanged. Handles may go
  off-edge when zoomed past the selection. Faithful to gpspix, where the
  axis window and the marker selection are already separate concepts.
- **B. Wheel zooms the selection.** Simpler (one range), but on a
  multi-year axis a few-days selection is sub-pixel and undraggable —
  the exact problem gpspix axis zoom solves.
- **C. Axis and selection zoom together** (gpspix's "time zoom in" button
  sets axis := between markers). Couples inspection to filtering; rejected
  because the user listed range-adjust (slider) and zoom (wheel) as
  separate actions.

## Design

- Floating panel, top-left over the map, below the "Include subfolders"
  status strip; ~400 logical px wide (clamped to viewport), semi-transparent
  dark frame like the attribution pill. Bottom dock removed; map regains
  full height; attribution anchor returns to `-8` (was `-72` to clear dock).
- Layout inside panel: histogram bars rising from an axis line (re-binned
  over the axis window, dimmed outside the selection), tick marks, two
  handles **on** the axis (green, gpspix-like), axis-window end dates
  under the axis ends, a status line `"<sel start>..<sel end> · N shown"`,
  and buttons `Reset` (axis + selection back to full) and
  `View filtered (N)` (unchanged scope behavior, Task 11).
- Interactions:
  - Mouse wheel over the panel: zoom axis window around the cursor
    timestamp (factor per notch, exponential in scroll delta). The panel
    explicitly consumes `smooth_scroll_delta` while hovered (and is
    rendered before the map widget in code order) so the map does not
    zoom underneath. Walkers itself gates on `ui_contains_pointer`, but
    explicit consumption does not depend on layer hit-testing order.
  - Drag a handle (within ~8 px): move that selection end, clamped to the
    full range with the existing one-bin minimum gap (`clamp_time_range`).
  - Drag the histogram background: pan the axis window sideways, clamped
    inside the full range. (Builder's call, stated to user: otherwise a
    zoomed window has no way to reach adjacent periods except zooming out.)
  - Click (no drag) does nothing. gpspix click-to-select-nearest-photo
    and scrub are non-goals here.
- State: new `MapState.timeline_view: (i64, i64)` axis window, `(0, 0)` =
  unset → full range (same convention as `time_range`); new drag enum
  replacing `timeline_handle: Option<bool>`:
  `StartSel | EndSel | Pan { grab_ts }`. `finish_scan` clamps both ranges
  into a new full range; regenerated full range resets neither unless
  out of bounds (clamp only, mirroring `time_range` handling).
- Pure logic in `src/map/timeline.rs`: `histogram_range(index, lo, hi)`
  (existing `histogram` becomes the full-range case),
  `zoom_axis(view, full, center_ts, factor)` (cursor-anchored, clamped
  inside full, minimum span 1 s, maximum = full),
  `pan_axis(view, full, delta)` (shift clamped inside full),
  `wheel_factor(delta_y)` (per-notch exponential). Cache key becomes
  `(photos_generation, axis_window)` since bins now depend on the window.
- `zoom_time_range` (Task 11 selection-zoom helper + Zoom button) is
  removed; wheel zoom supersedes it. Its test goes with it.
- Empty/degenerate index: no panel (the existing center "No geotagged
  photos" message covers it); a single-timestamp index keeps the previous
  single-date label behavior inside the panel area — simplest consistent
  choice: panel only when full span > 0, otherwise nothing.

## Non-goals

- gpspix extras: scale bar, click/scrub-to-select photo by time,
  red selected-photo time marker. Task 12 hover card is next and separate.

## Verification

RED→GREEN unit tests for `zoom_axis` (cursor anchoring, clamps, min span),
`pan_axis` (clamps), `histogram_range` (window subset), `wheel_factor`.
Gates: `cargo fmt`, clippy `-D warnings`, full tests, release build.
GUI smoke (release exe, automated wheel/drag at known panel coordinates):
wheel over panel zooms axis only (map zoom unchanged), wheel over map
still zooms map, handle drag changes selection + count, background drag
pans axis, Reset restores, View filtered still scopes. Separate commit
`feat: move timeline histogram to top-left panel with wheel axis zoom`,
before resuming Task 12.
