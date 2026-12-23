//! Timeline histogram + range/axis logic for the map panel. Pure
//! logic; the panel widget itself lives in `map/ui.rs`.
//!
//! Two ranges exist: the *axis window* (`timeline_view`, what span of
//! history the histogram displays, zoomed by the mouse wheel) and the
//! *selection* (`time_range`, what filters the map, dragged via the
//! axis handles).

use std::path::PathBuf;
use std::sync::Arc;

use crate::map::spatial::SpatialIndex;

pub const HISTOGRAM_BINS: usize = 120;

/// `(absolute bucket id, count)` pairs from [`histogram_window`].
pub type TimelineBuckets = Arc<Vec<(i64, u32)>>;

/// Cache entry for [`histogram_window`], keyed by photo generation,
/// axis span, and first visible bucket id.
pub struct TimelineCache {
    pub generation: u64,
    pub span: i64,
    pub first_id: i64,
    pub buckets: TimelineBuckets,
    pub full: (i64, i64),
}

/// What the user is dragging on the timeline panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TimelineDrag {
    /// Selection start handle.
    Start,
    /// Selection end handle.
    End,
    /// Histogram background: pans the axis window (grabbed timestamp
    /// follows the pointer).
    Pan { grab_ts: i64 },
}

/// Invisible grab half-width (points) around a selection handle. The
/// painted pill is only 10pt wide, so this tolerance is what users
/// actually aim at; 14pt each side keeps a press that is visibly
/// "on the handle" from falling through to an axis pan (which at
/// full view is a no-op, i.e. reads as the handle being dead).
pub const HANDLE_GRAB_TOLERANCE: f32 = 14.0;

/// Invisible grab padding (points) added on both sides of the
/// painted histogram inside the panel widget's allocated rect. A
/// selection bound at the edge (the default full-range selection)
/// paints its handle flush with the histogram edge, half outside
/// it; without this padding that outer half is unpressable.
pub const HANDLE_GRAB_PAD: f32 = 10.0;

/// Classify a timeline press at `pos` (points; may sit in the grab
/// padding outside `rect`). Off-view bounds
/// (`start_out` / `end_out`) grab from their edge zone; otherwise
/// the nearer handle within [`HANDLE_GRAB_TOLERANCE`] wins (ties go
/// to Start, preserving the previous behaviour for narrow
/// selections whose zones overlap); anything else pans the axis
/// from `grab_ts`.
pub fn timeline_drag_at(
    pos: egui::Pos2,
    rect: egui::Rect,
    start_x: f32,
    end_x: f32,
    start_out: bool,
    end_out: bool,
    grab_ts: i64,
) -> TimelineDrag {
    let tol = HANDLE_GRAB_TOLERANCE;
    let near_start = (pos.x - start_x).abs() <= tol;
    let near_end = (pos.x - end_x).abs() <= tol;
    // Grabbing an off-view edge (chevron side) sets that bound
    // directly; the zone extends into the side padding.
    let near_left_edge = start_out && pos.x - rect.min.x <= tol;
    let near_right_edge = end_out && rect.right() - pos.x <= tol;
    if near_left_edge {
        TimelineDrag::Start
    } else if near_right_edge {
        TimelineDrag::End
    } else if near_start && (!near_end || (pos.x - start_x).abs() <= (pos.x - end_x).abs()) {
        TimelineDrag::Start
    } else if near_end {
        TimelineDrag::End
    } else {
        TimelineDrag::Pan { grab_ts }
    }
}

/// Absolute bucket index of `ts` on a grid of [`HISTOGRAM_BINS`]
/// buckets per `span` seconds anchored at `anchor`. Floored for any
/// argument order. Callers guarantee `span > 0`.
fn bucket_id(ts: i64, anchor: i64, span: i64) -> i64 {
    (((ts - anchor) as i128 * HISTOGRAM_BINS as i128).div_euclid(span as i128)) as i64
}

/// Map a hovered photo's timestamp to its absolute timeline bucket
/// (see [`bucket_id`]), or `None` when the date falls outside the
/// visible axis window. Outside dates are never clamped to an edge
/// (that would falsely imply the photo sits there); a degenerate
/// single-point window highlights its only instant as bucket 0.
pub fn hover_bucket(ts: i64, view: (i64, i64), anchor: i64) -> Option<i64> {
    let span = view.1 - view.0;
    if span <= 0 {
        return (ts == view.0).then_some(0);
    }
    if ts < view.0 || ts > view.1 {
        return None;
    }
    Some(bucket_id(ts, anchor, span))
}

/// Index of the candidate photo whose timestamp is closest to `ts`
/// (the histogram pointer position scrubbing the map preview).
/// Equidistant ties go to the earlier photo, then to path order, so
/// sweeping the pointer moves through photos deterministically.
/// Candidates are caller-filtered (viewport + selection range) and
/// may contain stale ids, which are skipped.
pub fn nearest_photo_at(index: &SpatialIndex, candidates: &[u32], ts: i64) -> Option<u32> {
    let mut best: Option<(u64, i64, &PathBuf, u32)> = None;
    for &i in candidates {
        let Some(photo) = index.photos().get(i as usize) else {
            continue;
        };
        let candidate = (
            photo.timestamp.saturating_sub(ts).unsigned_abs(),
            photo.timestamp,
            &photo.path,
            i,
        );
        if best.is_none_or(|current| candidate < current) {
            best = Some(candidate);
        }
    }
    best.map(|(_, _, _, i)| i)
}

/// Full `(min, max)` timestamp range over the index; `(0, 0)` if empty.
pub fn full_range(index: &SpatialIndex) -> (i64, i64) {
    index
        .photos()
        .iter()
        .map(|photo| photo.timestamp)
        .fold(None, |acc: Option<(i64, i64)>, ts| {
            Some(match acc {
                Some((lo, hi)) => (lo.min(ts), hi.max(ts)),
                None => (ts, ts),
            })
        })
        .unwrap_or((0, 0))
}

/// Buckets overlapping the axis `view`, as `(absolute bucket id,
/// count)` pairs in ascending id order. Bucket width is
/// `view_span / HISTOGRAM_BINS` on a grid anchored at `full.0`, so at
/// a fixed span a bucket's count never changes while panning — bars
/// slide instead of being repartitioned (and visibly jiggling) every
/// frame. Edge buckets are partial: they also count photos just
/// outside the view that share their bucket. A zero-span view yields
/// the single bucket 0 holding photos exactly at `view.0`.
pub fn histogram_window(
    index: &SpatialIndex,
    full: (i64, i64),
    view: (i64, i64),
) -> Vec<(i64, u32)> {
    let span = view.1 - view.0;
    if span <= 0 {
        let count = index
            .photos()
            .iter()
            .filter(|photo| photo.timestamp == view.0)
            .count() as u32;
        return vec![(0, count)];
    }
    let anchor = full.0;
    let first = bucket_id(view.0, anchor, span);
    let last = bucket_id(view.1, anchor, span);
    let mut buckets: Vec<(i64, u32)> = (first..=last).map(|id| (id, 0)).collect();
    for photo in index.photos() {
        let id = bucket_id(photo.timestamp, anchor, span);
        if id >= first && id <= last {
            buckets[(id - first) as usize].1 += 1;
        }
    }
    buckets
}

/// One easing step for the histogram's normalization scale toward
/// `target`: `current` snaps to `target` on the first frame (0 =
/// unset) and when within 0.05 of it, otherwise moves 35% of the way
/// — monotonic, no overshoot. Easing the scale (rather than snapping
/// to each view's max bin) keeps bar heights from jumping in sync
/// when the tallest bucket splits, merges, or leaves the view
/// during a pan/zoom.
pub fn smooth_scale(current: f32, target: f32) -> f32 {
    if !current.is_finite() || current <= 0.0 {
        return target;
    }
    if !target.is_finite() || target <= 0.0 {
        return current;
    }
    let next = current + (target - current) * 0.35;
    if (next - target).abs() < 0.05 {
        target
    } else {
        next
    }
}

/// egui scroll units per wheel notch: a 120-unit OS notch arrives
/// as `smooth_scroll_delta` pieces summing to 40.0 (measured).
pub const WHEEL_STEP_DELTA: f32 = 40.0;

/// Plan discrete axis-zoom steps from accumulated wheel delta:
/// returns `(new accumulator, signed steps)` where +1 step is one
/// wheel notch zooming in (see [`wheel_factor`]). egui's smooth
/// scroll spreads a notch over many frames; applying those
/// micro-deltas directly mutates the span every frame, so bucket
/// counts/heights repaint chaotically while settling. Accumulating
/// to whole notches keeps the span constant between steps. A step
/// fires once the accumulator passes half a notch (the smoothed
/// pieces of one notch sum to ~[`WHEEL_STEP_DELTA`] with float
/// noise, so firing at exactly the full amount can miss a notch
/// entirely; firing at half keeps latency at ~2 frames and the
/// long-run rate at one step per notch). At most 4 steps per
/// frame; excess delta is dropped (remainder clamped below one
/// notch). Non-finite input resets the accumulator.
pub fn timeline_wheel_steps(accum: f32, delta_y: f32) -> (f32, i32) {
    let mut a = accum + delta_y;
    if !a.is_finite() {
        return (0.0, 0);
    }
    let fire = WHEEL_STEP_DELTA / 2.0;
    let mut steps: i32 = 0;
    while a > fire && steps < 4 {
        a -= WHEEL_STEP_DELTA;
        steps += 1;
    }
    while a < -fire && steps > -4 {
        a += WHEEL_STEP_DELTA;
        steps -= 1;
    }
    (a.clamp(-39.0, 39.0), steps)
}

/// Normalize a range into `full` (swap ends, clamp inside).
fn clamp_into(range: (i64, i64), full: (i64, i64)) -> (i64, i64) {
    let (mut start, mut end) = range;
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    start = start.clamp(full.0, full.1);
    end = end.clamp(full.0, full.1);
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    (start, end)
}

/// Zoom the axis window by `factor` (<1 = in, >1 = out) anchored at
/// `center_ts` (clamped into the view first), kept inside `full`.
/// Minimum span is 1 second; maximum is the full range. A degenerate
/// full range is returned unchanged. Non-positive/non-finite factors
/// leave the (clamped) view unchanged.
pub fn zoom_axis(view: (i64, i64), full: (i64, i64), center_ts: i64, factor: f64) -> (i64, i64) {
    if full.1 <= full.0 {
        return full;
    }
    let view = clamp_into(view, full);
    if !factor.is_finite() || factor <= 0.0 {
        return view;
    }
    let full_span = (full.1 - full.0) as f64;
    let span = view.1 - view.0;
    let center = if span > 0 {
        center_ts.clamp(view.0, view.1)
    } else {
        center_ts.clamp(full.0, full.1)
    };
    let frac = if span > 0 {
        (center - view.0) as f64 / span as f64
    } else {
        0.5
    };
    let base = if span > 0 { span as f64 } else { full_span };
    let new_span = (base * factor).round().clamp(1.0, full_span) as i64;
    let mut start = center - (frac * new_span as f64).round() as i64;
    start = start.clamp(full.0, full.1 - new_span);
    (start, start + new_span)
}

/// Which selection bounds lie outside the visible axis window:
/// `(start_outside_left, end_outside_right)`. Used to hide the normal
/// axis handles on off-view sides (drawn flush at the edge they would
/// misleadingly look like the filter follows the zoom).
pub fn selection_outside(range: (i64, i64), view: (i64, i64)) -> (bool, bool) {
    (range.0 < view.0, range.1 > view.1)
}

/// Shift the axis window by `delta` seconds, clamped inside `full`.
/// A window spanning all of `full` cannot pan.
pub fn pan_axis(view: (i64, i64), full: (i64, i64), delta: i64) -> (i64, i64) {
    if full.1 <= full.0 {
        return full;
    }
    let view = clamp_into(view, full);
    let span = view.1 - view.0;
    if span >= full.1 - full.0 {
        return full;
    }
    let start = view.0.saturating_add(delta).clamp(full.0, full.1 - span);
    (start, start + span)
}

/// Span multiplier for a wheel delta. egui reports wheel-up (away
/// from the user, zoom in) as positive `delta_y`, so positive deltas
/// shrink the span. The timeline applies this per discrete step of
/// [`WHEEL_STEP_DELTA`] units (≈0.82× per notch).
pub fn wheel_factor(delta_y: f32) -> f64 {
    (-delta_y as f64 * 0.005).exp()
}

/// Clamp a range inside `full`, correcting swapped ends and enforcing
/// a minimum gap of one histogram bin (unless the full span is 0).
pub fn clamp_time_range(range: (i64, i64), full: (i64, i64)) -> (i64, i64) {
    let span = full.1 - full.0;
    if span <= 0 {
        return full;
    }
    let (mut start, mut end) = range;
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    start = start.clamp(full.0, full.1);
    end = end.clamp(full.0, full.1);
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    let gap = (span / HISTOGRAM_BINS as i64).max(1);
    if end - start < gap {
        end = (start + gap).min(full.1);
        if end - start < gap {
            start = (end - gap).max(full.0);
        }
    }
    (start, end)
}

impl crate::map::MapState {
    /// Timestamp of the photo currently displayed in the hover
    /// preview (the stack entry at the hover index, so arrow-cycling
    /// a stack retargets it), resolved the same way the preview card
    /// resolves it: by the stack's photo index when the path still
    /// matches, else by path lookup. `None` when no preview is up.
    pub fn hover_timestamp(&self) -> Option<i64> {
        let hover = self.hover.as_ref()?;
        let path = hover.stack.get(hover.index)?;
        let photo = hover
            .photo_indices
            .get(hover.index)
            .and_then(|&i| self.index.photos().get(i as usize))
            .filter(|p| &p.path == path)
            .or_else(|| self.index.photos().iter().find(|p| &p.path == path))?;
        Some(photo.timestamp)
    }

    /// Absolute buckets over the axis `view` + full range, cached by
    /// photo generation, span, and first bucket — panning at a fixed
    /// span still rebuilds the bucket list (different buckets are in
    /// view), but the counts come from the anchored grid.
    pub fn timeline_data(&mut self, view: (i64, i64)) -> (TimelineBuckets, (i64, i64)) {
        let full = full_range(&self.index);
        let span = (view.1 - view.0).max(0);
        let first_id = if span > 0 {
            bucket_id(view.0, full.0, span)
        } else {
            0
        };
        if let Some(cache) = &self.timeline_cache
            && cache.generation == self.photos_generation
            && cache.span == span
            && cache.first_id == first_id
        {
            return (Arc::clone(&cache.buckets), cache.full);
        }
        let buckets = Arc::new(histogram_window(&self.index, full, view));
        self.timeline_cache = Some(TimelineCache {
            generation: self.photos_generation,
            span,
            first_id,
            buckets: Arc::clone(&buckets),
            full,
        });
        (buckets, full)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::map::spatial::{GeoPhoto, SpatialIndex, latlon_to_mercator};

    use super::{
        HANDLE_GRAB_TOLERANCE, TimelineDrag, clamp_time_range, full_range, histogram_window,
        hover_bucket, nearest_photo_at, pan_axis, selection_outside, smooth_scale,
        timeline_drag_at, timeline_wheel_steps, wheel_factor, zoom_axis,
    };
    use crate::map::HoverState;
    use crate::map::MapState;

    fn photo(timestamp: i64) -> GeoPhoto {
        GeoPhoto {
            path: PathBuf::from("x.jpg"),
            lat: 48.858333,
            lon: 2.294444,
            mercator: latlon_to_mercator(48.858333, 2.294444),
            timestamp,
            orientation: 1,
        }
    }

    fn index_with(timestamps: &[i64]) -> SpatialIndex {
        let mut index = SpatialIndex::new();
        for &ts in timestamps {
            index.push(photo(ts));
        }
        index
    }

    fn state_with_timestamps(timestamps: &[i64]) -> MapState {
        let mut state = MapState::new(false);
        for (i, &ts) in timestamps.iter().enumerate() {
            let mut photo = photo(ts);
            photo.path = PathBuf::from(format!("p{i}.jpg"));
            state.index.push(photo);
        }
        state
    }

    #[test]
    fn hover_timestamp_resolves_displayed_photo() {
        let mut state = state_with_timestamps(&[100, 200, 300]);
        assert_eq!(state.hover_timestamp(), None, "no hover, no timestamp");
        state.hover = Some(HoverState {
            stack: vec![PathBuf::from("p0.jpg"), PathBuf::from("p1.jpg")],
            index: 1,
            bucket_anchor: [0.0, 0.0],
            photo_indices: vec![0, 1],
        });
        assert_eq!(state.hover_timestamp(), Some(200));
        // Arrow-cycling the stack moves the highlight to the new photo.
        state.hover.as_mut().unwrap().index = 0;
        assert_eq!(state.hover_timestamp(), Some(100));
        // A stale photo index falls back to the stack path lookup.
        state.hover.as_mut().unwrap().photo_indices = vec![2, 2];
        assert_eq!(state.hover_timestamp(), Some(100));
        // Unknown path resolves to nothing.
        state.hover.as_mut().unwrap().stack = vec![PathBuf::from("gone.jpg")];
        state.hover.as_mut().unwrap().index = 0;
        assert_eq!(state.hover_timestamp(), None);
    }

    #[test]
    fn nearest_photo_at_picks_closest_timestamp_within_candidates() {
        let index = index_with(&[100, 200, 300]);
        assert_eq!(nearest_photo_at(&index, &[0, 1, 2], 240), Some(1));
        assert_eq!(nearest_photo_at(&index, &[0, 1, 2], 90), Some(0));
        // Equidistant: the earlier photo wins (stable scrub direction).
        assert_eq!(nearest_photo_at(&index, &[0, 1, 2], 250), Some(1));
        // Only candidates are considered (the caller pre-filters by
        // viewport + selection range).
        assert_eq!(nearest_photo_at(&index, &[2], 100), Some(2));
        assert_eq!(nearest_photo_at(&index, &[], 100), None);
        // Stale candidate ids are skipped, not panicked on.
        assert_eq!(nearest_photo_at(&index, &[99], 100), None);
    }

    #[test]
    fn hover_bucket_maps_edges_without_clamping() {
        let view = (0, 1200);
        assert_eq!(hover_bucket(600, view, 0), Some(60));
        assert_eq!(hover_bucket(0, view, 0), Some(0));
        // The far edge lands in the last absolute bucket.
        assert_eq!(hover_bucket(1200, view, 0), Some(120));
        assert_eq!(hover_bucket(1199, view, 0), Some(119));
        // Outside the zoomed axis view: no highlight (never clamped
        // to an edge, which would imply the date sits there).
        assert_eq!(hover_bucket(-1, view, 0), None);
        assert_eq!(hover_bucket(1201, view, 0), None);
    }

    #[test]
    fn histogram_window_empty_is_single_zero_bucket() {
        let index = SpatialIndex::new();
        assert_eq!(full_range(&index), (0, 0));
        assert_eq!(histogram_window(&index, (0, 0), (0, 0)), vec![(0, 0)]);
    }

    #[test]
    fn histogram_window_single_photo_degenerate_span() {
        let index = index_with(&[42]);
        let full = full_range(&index);
        assert_eq!(full, (42, 42));
        assert_eq!(histogram_window(&index, full, full), vec![(0, 1)]);
    }

    #[test]
    fn clamp_corrections() {
        let full = (0, 1200);
        // start > end is corrected
        assert_eq!(clamp_time_range((800, 200), full), (200, 800));
        // out-of-full values clamp inside
        assert_eq!(clamp_time_range((-50, 5000), full), (0, 1200));
        // reset identity
        assert_eq!(clamp_time_range(full, full), full);
        // minimum one-bin gap (span 1200 / 120 bins = 10s per bin)
        let (s, e) = clamp_time_range((100, 101), full);
        assert!(e - s >= 10, "gap enforced: {:?}", (s, e));
        assert!(s >= full.0 && e <= full.1);
        // degenerate full range passes through
        assert_eq!(clamp_time_range((5, 9), (7, 7)), (7, 7));
        assert_eq!(clamp_time_range((5, 9), (0, 0)), (0, 0));
    }

    #[test]
    fn zoom_axis_anchors_on_cursor_and_clamps() {
        let full = (0, 1200);
        assert_eq!(zoom_axis(full, full, 600, 0.5), (300, 900));
        assert_eq!(zoom_axis((300, 900), full, 600, 100.0), full);
        let tiny = zoom_axis(full, full, 600, 0.0001);
        assert!(tiny.1 - tiny.0 >= 1, "min span: {tiny:?}");
        assert!(tiny.0 >= full.0 && tiny.1 <= full.1 && tiny.0 <= 600 && 600 <= tiny.1);
        assert_eq!(zoom_axis(full, full, 9999, 0.5), (600, 1200));
        assert_eq!(zoom_axis((7, 7), (7, 7), 7, 0.5), (7, 7));
    }

    #[test]
    fn selection_outside_flags_bounds_beyond_zoomed_view() {
        // Axis zoomed inside the filter: both bounds off-view.
        assert_eq!(selection_outside((0, 1200), (300, 900)), (true, true));
        // Fully inside: no indicators.
        assert_eq!(selection_outside((400, 800), (300, 900)), (false, false));
        // Bounds exactly at the edges are inside (handles drawn there).
        assert_eq!(selection_outside((300, 900), (300, 900)), (false, false));
        // One-sided overflow.
        assert_eq!(selection_outside((800, 1500), (300, 900)), (false, true));
        assert_eq!(selection_outside((0, 500), (300, 900)), (true, false));
    }

    #[test]
    fn pan_axis_shifts_and_clamps_inside_full() {
        let full = (0, 1200);
        assert_eq!(pan_axis((0, 300), full, -50), (0, 300), "clamped at left");
        assert_eq!(
            pan_axis((0, 300), full, 2000),
            (900, 1200),
            "clamped at right"
        );
        assert_eq!(pan_axis((300, 600), full, 100), (400, 700));
        assert_eq!(pan_axis(full, full, 500), full, "full view cannot pan");
    }

    #[test]
    fn wheel_factor_is_exponential_and_finite() {
        assert!((wheel_factor(0.0) - 1.0).abs() < 1e-9);
        assert!((wheel_factor(100.0) - 0.6065).abs() < 1e-3);
        assert!((wheel_factor(-100.0) - 1.6487).abs() < 1e-3);
        assert!(wheel_factor(10_000.0).is_finite());
        assert!(wheel_factor(-10_000.0).is_finite());
    }

    #[test]
    fn timeline_drag_at_grabs_handles_within_tolerance() {
        let at = |x: f32| egui::pos2(x, 0.0);
        // Rect 0..100, handles at 20 and 80, both bounds in view.
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(100.0, 10.0));
        let classify = |x: f32| timeline_drag_at(at(x), rect, 20.0, 80.0, false, false, 42);
        assert_eq!(classify(20.0), TimelineDrag::Start);
        assert_eq!(classify(80.0), TimelineDrag::End);
        // Just inside the tolerance still grabs (the painted pill is
        // far narrower than the zone users aim at).
        assert_eq!(
            classify(20.0 + HANDLE_GRAB_TOLERANCE - 0.5),
            TimelineDrag::Start
        );
        assert_eq!(
            classify(80.0 - HANDLE_GRAB_TOLERANCE + 0.5),
            TimelineDrag::End
        );
        // Just outside both zones pans the axis instead.
        assert_eq!(
            classify(20.0 + HANDLE_GRAB_TOLERANCE + 0.5),
            TimelineDrag::Pan { grab_ts: 42 }
        );
        assert_eq!(classify(50.0), TimelineDrag::Pan { grab_ts: 42 });
    }

    #[test]
    fn timeline_drag_at_nearest_handle_wins_when_zones_overlap() {
        let at = |x: f32| egui::pos2(x, 0.0);
        // Narrow selection: handles 48 and 52, zones overlap.
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(100.0, 10.0));
        let classify = |x: f32| timeline_drag_at(at(x), rect, 48.0, 52.0, false, false, 7);
        assert_eq!(classify(49.0), TimelineDrag::Start);
        assert_eq!(classify(51.0), TimelineDrag::End);
        // Exact tie goes to Start (previous behaviour).
        assert_eq!(classify(50.0), TimelineDrag::Start);
    }

    #[test]
    fn timeline_drag_at_off_view_edges_grab_from_padding() {
        let at = |x: f32| egui::pos2(x, 0.0);
        // Both bounds off-view (axis zoomed inside the selection):
        // handle xs clamp to the rect edges.
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(100.0, 10.0));
        let classify = |x: f32| timeline_drag_at(at(x), rect, 0.0, 100.0, true, true, 9);
        // In the left grab padding, outside the painted rect.
        assert_eq!(classify(-5.0), TimelineDrag::Start);
        assert_eq!(classify(105.0), TimelineDrag::End);
        // Inside the edge zones.
        assert_eq!(classify(3.0), TimelineDrag::Start);
        assert_eq!(classify(97.0), TimelineDrag::End);
        // Middle still pans.
        assert_eq!(classify(50.0), TimelineDrag::Pan { grab_ts: 9 });
    }

    #[test]
    fn histogram_window_counts_follow_absolute_buckets_when_panning() {
        // Span 1200s over 120 buckets = 10s buckets anchored at full.0.
        // A cluster at 700..703s is bucket 70 in every view with this
        // span, so panning cannot split/merge it between frames.
        let index = index_with(&[700, 701, 702, 703]);
        let full = (0, 2400);
        let a = histogram_window(&index, full, (0, 1200));
        let b = histogram_window(&index, full, (600, 1800));
        let count = |w: &Vec<(i64, u32)>, id: i64| {
            w.iter().find(|(bucket, _)| *bucket == id).map(|(_, c)| *c)
        };
        assert_eq!(count(&a, 70), Some(4));
        assert_eq!(
            count(&b, 70),
            Some(4),
            "same absolute bucket keeps its count while panning"
        );
        assert_eq!(b.iter().map(|(_, c)| *c).sum::<u32>(), 4);
    }

    #[test]
    fn histogram_window_full_view_matches_bucket_math() {
        let index = index_with(&[0, 60, 119, 120, 240]);
        let full = (0, 240);
        let window = histogram_window(&index, full, full);
        let count = |id: i64| {
            window
                .iter()
                .find(|(bucket, _)| *bucket == id)
                .map(|(_, c)| *c)
        };
        assert_eq!(count(0), Some(1), "ts=0 in bucket 0");
        assert_eq!(count(30), Some(1), "ts=60 in bucket 30");
        assert_eq!(count(59), Some(1), "ts=119 in bucket 59");
        assert_eq!(count(60), Some(1), "ts=120 in bucket 60");
        assert_eq!(count(120), Some(1), "max ts in last bucket");
        assert_eq!(window.iter().map(|(_, c)| *c).sum::<u32>(), 5);
    }

    #[test]
    fn hover_bucket_uses_the_absolute_grid() {
        assert_eq!(hover_bucket(700, (0, 1200), 0), Some(70));
        assert_eq!(hover_bucket(700, (600, 1800), 0), Some(70));
        assert_eq!(hover_bucket(599, (600, 1800), 0), None);
        assert_eq!(hover_bucket(1800, (600, 1800), 0), Some(180));
        assert_eq!(hover_bucket(600, (600, 600), 0), Some(0));
        assert_eq!(hover_bucket(601, (600, 600), 0), None);
    }

    #[test]
    fn smooth_scale_snaps_first_frame_and_eases_without_overshoot() {
        assert_eq!(smooth_scale(0.0, 42.0), 42.0);
        let mut s = 100.0;
        for _ in 0..30 {
            if s == 10.0 {
                break;
            }
            let n = smooth_scale(s, 10.0);
            assert!(n >= 10.0 && n < s, "shrinking easing: {s} -> {n}");
            s = n;
        }
        assert_eq!(s, 10.0);
        let mut s = 10.0;
        for _ in 0..30 {
            if s == 100.0 {
                break;
            }
            let n = smooth_scale(s, 100.0);
            assert!(n <= 100.0 && n > s, "growing easing: {s} -> {n}");
            s = n;
        }
        assert_eq!(s, 100.0);
    }

    #[test]
    fn timeline_wheel_steps_accumulate_to_whole_notches() {
        // Steps fire past half a notch (20 units), subtract a whole
        // notch (40); remainder may sit negative as delta credit.
        assert_eq!(timeline_wheel_steps(0.0, 100.0), (20.0, 2));
        assert_eq!(timeline_wheel_steps(0.0, 20.0), (20.0, 0));
        assert_eq!(timeline_wheel_steps(20.0, 12.0), (-8.0, 1));
        assert_eq!(timeline_wheel_steps(32.0, 12.0), (4.0, 1));
        // Steady state: a full notch from the leftover credit fires
        // exactly one step and returns to it.
        assert_eq!(timeline_wheel_steps(-15.0, 40.0), (-15.0, 1));
        assert_eq!(timeline_wheel_steps(0.0, -60.0), (-20.0, -1));
        // Opposite deltas cancel in the accumulator.
        assert_eq!(timeline_wheel_steps(36.0, -80.0), (-4.0, -1));
        // One frame applies at most 4 steps; excess is dropped.
        let (remainder, steps) = timeline_wheel_steps(0.0, 4000.0);
        assert_eq!(steps, 4);
        assert!(remainder.abs() < 40.0, "remainder clamped: {remainder}");
        // Non-finite input resets to a clean accumulator.
        assert_eq!(timeline_wheel_steps(0.0, f32::NAN), (0.0, 0));
    }

    #[test]
    fn histogram_window_counts_only_buckets_overlapping_view() {
        let index = index_with(&[0, 60, 119, 120, 240]);
        let full = (0, 240);
        // Span 120s = 1s buckets: window (120, 240) covers ids 120..=240.
        let window = histogram_window(&index, full, (120, 240));
        let count = |id: i64| {
            window
                .iter()
                .find(|(bucket, _)| *bucket == id)
                .map(|(_, c)| *c)
        };
        assert_eq!(count(120), Some(1), "ts=120 in first window bucket");
        assert_eq!(count(240), Some(1), "ts=240 in last window bucket");
        assert_eq!(count(119), None, "ts=119's bucket is outside the view");
        assert_eq!(window.iter().map(|(_, c)| *c).sum::<u32>(), 2);
        let empty = histogram_window(&index, (0, 2400), (1000, 2000));
        assert!(empty.iter().all(|&(_, n)| n == 0));
    }
}
