//! Timeline histogram + range clamp for the map dock. Pure logic;
//! the dock widget itself lives in `map/ui.rs`.

use std::sync::Arc;

use crate::map::spatial::SpatialIndex;

pub const HISTOGRAM_BINS: usize = 120;

/// `(photo generation, bins, full range)` cache entry on MapState.
pub type TimelineCache = (u64, Arc<Vec<u32>>, (i64, i64));

/// 120-bin histogram over the index's full timestamp range.
/// Empty index -> zero bins and `(0, 0)`; a single timestamp -> all in
/// bin 0 with a degenerate `(ts, ts)` range.
pub fn histogram(index: &SpatialIndex) -> (Vec<u32>, (i64, i64)) {
    let mut bins = vec![0u32; HISTOGRAM_BINS];
    let full = index
        .photos()
        .iter()
        .map(|photo| photo.timestamp)
        .fold(None, |acc: Option<(i64, i64)>, ts| {
            Some(match acc {
                Some((lo, hi)) => (lo.min(ts), hi.max(ts)),
                None => (ts, ts),
            })
        })
        .unwrap_or((0, 0));
    if index.is_empty() {
        return (bins, full);
    }
    let span = full.1 - full.0;
    for photo in index.photos() {
        let bin = if span <= 0 {
            0
        } else {
            (((photo.timestamp - full.0) as i128 * HISTOGRAM_BINS as i128) / span as i128)
                .min(HISTOGRAM_BINS as i128 - 1) as usize
        };
        bins[bin] += 1;
    }
    (bins, full)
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

/// gpspix-style time-scale zoom: shrink the range to its central half.
/// Repeated clicks narrow to a few days/seconds. Unlike
/// `clamp_time_range` this enforces no minimum gap (zooming must be
/// able to pass below one full-range bin); a subsequent handle drag
/// re-applies the gap. Degenerate ranges are unchanged.
pub fn zoom_time_range(range: (i64, i64), full: (i64, i64)) -> (i64, i64) {
    let (mut start, mut end) = range;
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    start = start.clamp(full.0, full.1);
    end = end.clamp(full.0, full.1);
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    let span = end - start;
    if span <= 1 {
        return (start, end);
    }
    let quarter = (span / 4).max(1);
    (start + quarter, end - quarter)
}

impl crate::map::MapState {
    /// Histogram + full range, cached by photo generation.
    pub fn timeline_data(&mut self) -> (Arc<Vec<u32>>, (i64, i64)) {
        if let Some((generation, bins, full)) = &self.timeline_cache
            && *generation == self.photos_generation
        {
            return (Arc::clone(bins), *full);
        }
        let (bins, full) = histogram(&self.index);
        let bins = Arc::new(bins);
        self.timeline_cache = Some((self.photos_generation, Arc::clone(&bins), full));
        (bins, full)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::map::spatial::{GeoPhoto, SpatialIndex, latlon_to_mercator};

    use super::{HISTOGRAM_BINS, clamp_time_range, histogram, zoom_time_range};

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

    #[test]
    fn histogram_empty_is_zero_bins_and_origin_range() {
        let (bins, full) = histogram(&SpatialIndex::new());
        assert_eq!(bins.len(), HISTOGRAM_BINS);
        assert!(bins.iter().all(|&n| n == 0));
        assert_eq!(full, (0, 0));
    }

    #[test]
    fn histogram_bins_min_max_and_middle() {
        let (bins, full) = histogram(&index_with(&[0, 60, 119, 120, 240]));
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
        let (bins, full) = histogram(&index_with(&[42]));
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
    fn zoom_time_range_narrows_to_center_half() {
        let full = (0, 1200);
        assert_eq!(zoom_time_range(full, full), (300, 900));
        // Successive zooms keep shrinking toward the center.
        let mut range = full;
        for _ in 0..10 {
            let next = zoom_time_range(range, full);
            assert!(next.1 - next.0 <= range.1 - range.0, "shrinks or holds");
            assert!(next.0 >= full.0 && next.1 <= full.1);
            range = next;
        }
        assert!(
            range.1 - range.0 < 10,
            "narrows to a few seconds: {range:?}"
        );
        // Degenerate ranges are stable.
        assert_eq!(zoom_time_range((5, 5), (0, 10)), (5, 5));
        assert_eq!(zoom_time_range((0, 0), (0, 0)), (0, 0));
    }
}
