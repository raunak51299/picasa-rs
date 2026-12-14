//! Timeline histogram + range/axis logic for the map panel. Pure
//! logic; the panel widget itself lives in `map/ui.rs`.
//!
//! Two ranges exist: the *axis window* (`timeline_view`, what span of
//! history the histogram displays, zoomed by the mouse wheel) and the
//! *selection* (`time_range`, what filters the map, dragged via the
//! axis handles).

use std::sync::Arc;

use crate::map::spatial::SpatialIndex;

pub const HISTOGRAM_BINS: usize = 120;

/// `(photo generation, axis window, bins, full range)` cache entry.
pub type TimelineCache = (u64, (i64, i64), Arc<Vec<u32>>, (i64, i64));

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

/// Map a hovered photo's timestamp to its timeline highlight:
/// `(bin index, fraction across the axis)`, or `None` when the date
/// falls outside the visible axis window. The bin uses the same
/// integer math as [`histogram_range`], so the marker line (snapped
/// to that bin's bar by the caller) always agrees with the painted
/// bars.
/// Outside dates are never clamped to an edge (that would falsely
/// imply the photo sits there); a degenerate single-point window
/// highlights its only instant.
pub fn hover_highlight(ts: i64, view: (i64, i64), bins_len: usize) -> Option<(usize, f64)> {
    if bins_len == 0 || ts < view.0 || ts > view.1 {
        return None;
    }
    let span = view.1 - view.0;
    if span <= 0 {
        return Some((0, 0.0));
    }
    let bin = (((ts - view.0) as i128 * bins_len as i128) / span as i128).min(bins_len as i128 - 1)
        as usize;
    Some((bin, (ts - view.0) as f64 / span as f64))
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

/// 120-bin histogram over `[lo, hi]` only. A zero-span window puts
/// photos exactly at `lo` in bin 0; out-of-window photos are skipped.
pub fn histogram_range(index: &SpatialIndex, lo: i64, hi: i64) -> Vec<u32> {
    let mut bins = vec![0u32; HISTOGRAM_BINS];
    let span = hi - lo;
    for photo in index.photos() {
        let ts = photo.timestamp;
        let bin = if span <= 0 {
            if ts != lo {
                continue;
            }
            0
        } else {
            if ts < lo || ts > hi {
                continue;
            }
            (((ts - lo) as i128 * HISTOGRAM_BINS as i128) / span as i128)
                .min(HISTOGRAM_BINS as i128 - 1) as usize
        };
        bins[bin] += 1;
    }
    bins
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

/// Span multiplier for one wheel event. egui reports wheel-up (away
/// from the user, zoom in) as positive `delta_y` (~100 per notch), so
/// positive deltas shrink the span: one notch ≈ 0.61×.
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

    /// Bins over the axis `view` + full range, cached by photo
    /// generation and view.
    pub fn timeline_data(&mut self, view: (i64, i64)) -> (Arc<Vec<u32>>, (i64, i64)) {
        if let Some((generation, cached_view, bins, full)) = &self.timeline_cache
            && *generation == self.photos_generation
            && *cached_view == view
        {
            return (Arc::clone(bins), *full);
        }
        let full = full_range(&self.index);
        let bins = Arc::new(histogram_range(&self.index, view.0, view.1));
        self.timeline_cache = Some((self.photos_generation, view, Arc::clone(&bins), full));
        (bins, full)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::map::spatial::{GeoPhoto, SpatialIndex, latlon_to_mercator};

    use super::{
        HANDLE_GRAB_TOLERANCE, HISTOGRAM_BINS, TimelineDrag, clamp_time_range, full_range,
        histogram_range, hover_highlight, pan_axis, selection_outside, timeline_drag_at,
        wheel_factor, zoom_axis,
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
    fn hover_highlight_maps_timestamp_to_bin_and_fraction() {
        let view = (0, 1200);
        assert_eq!(hover_highlight(600, view, 120), Some((60, 0.5)));
        assert_eq!(hover_highlight(0, view, 120), Some((0, 0.0)));
        // The far edge lands in the last bin at fraction 1.
        assert_eq!(hover_highlight(1200, view, 120), Some((119, 1.0)));
        // One second before the end still maps inside the last bin.
        let (bin, frac) = hover_highlight(1199, view, 120).unwrap();
        assert_eq!(bin, 119);
        assert!((frac - 1199.0 / 1200.0).abs() < 1e-9);
        // Outside the zoomed axis view: no marker (never clamped to
        // an edge, which would imply the date sits there).
        assert_eq!(hover_highlight(-1, view, 120), None);
        assert_eq!(hover_highlight(1201, view, 120), None);
        // Degenerate inputs never highlight.
        assert_eq!(hover_highlight(600, view, 0), None);
        assert_eq!(hover_highlight(600, (600, 600), 120), Some((0, 0.0)));
        assert_eq!(hover_highlight(601, (600, 600), 120), None);
    }

    #[test]
    fn histogram_empty_is_zero_bins_and_origin_range() {
        let index = SpatialIndex::new();
        let full = full_range(&index);
        let bins = histogram_range(&index, full.0, full.1);
        assert_eq!(bins.len(), HISTOGRAM_BINS);
        assert!(bins.iter().all(|&n| n == 0));
        assert_eq!(full, (0, 0));
    }

    #[test]
    fn histogram_bins_min_max_and_middle() {
        let index = index_with(&[0, 60, 119, 120, 240]);
        let full = full_range(&index);
        let bins = histogram_range(&index, full.0, full.1);
        assert_eq!(full, (0, 240));
        // span 240 over 120 bins = 2s per bin
        assert_eq!(bins[0], 1, "ts=0 in first bin");
        assert_eq!(bins[30], 1, "ts=60 in bin 30");
        assert_eq!(bins[59], 1, "ts=119 in bin 59");
        assert_eq!(bins[60], 1, "ts=120 in bin 60");
        assert_eq!(bins[119], 1, "max ts lands in last bin");
        assert_eq!(bins.iter().sum::<u32>(), 5);
    }

    #[test]
    fn histogram_single_photo() {
        let index = index_with(&[42]);
        let full = full_range(&index);
        let bins = histogram_range(&index, full.0, full.1);
        assert_eq!(full, (42, 42));
        assert_eq!(bins.iter().sum::<u32>(), 1);
        assert_eq!(bins[0], 1);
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
    fn histogram_range_counts_only_inside_window() {
        let index = index_with(&[0, 60, 119, 120, 240]);
        let bins = histogram_range(&index, 120, 240);
        assert_eq!(bins.len(), HISTOGRAM_BINS);
        assert_eq!(bins[0], 1, "ts=120 in first window bin");
        assert_eq!(bins[HISTOGRAM_BINS - 1], 1, "ts=240 in last window bin");
        assert_eq!(bins.iter().sum::<u32>(), 2);
        let empty = histogram_range(&index, 1000, 2000);
        assert!(empty.iter().all(|&n| n == 0));
    }
}
