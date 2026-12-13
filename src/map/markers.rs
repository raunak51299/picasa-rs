//! Screen-space marker bucketing: co-located photos collapse into one
//! counted badge, and every interaction (hover/click/right-click) hits
//! the rendered buckets 1:1. Pure logic; the map widget lives in
//! `map/ui.rs`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::map::spatial::{GeoPhoto, SpatialIndex};

/// Greedy merge distance between a photo's screen position and a
/// bucket centroid, in logical px.
pub const MERGE_RADIUS_PX: f32 = 12.0;

#[derive(Clone, Debug, PartialEq)]
pub struct MarkerBucket {
    /// Mean Mercator coordinate of the bucket's members. The widget
    /// re-projects this every frame for drawing/hit-testing, so a
    /// cached bucket tracks pan/zoom exactly.
    pub anchor_mercator: [f64; 2],
    /// Screen centroid at bucket-build time (rendering re-projects
    /// `anchor_mercator` instead of trusting this cached value).
    pub screen_pos: egui::Pos2,
    /// Indices into `SpatialIndex::photos`, sorted by (timestamp, path).
    pub photo_indices: Vec<u32>,
    pub contains_current: bool,
}

/// Badge label: the exact count up to 99, then `99+`.
pub fn badge_text(count: usize) -> String {
    if count >= 100 {
        "99+".to_string()
    } else {
        count.to_string()
    }
}

/// Badge radius in logical px by member count: single photos keep the
/// classic ~4.5px dot; badges are ~20px across and widen for 2-3 chars.
/// Labels with 3+ characters (`99+`) get +4px so the `+` clears the
/// stroke; they render as stadium pills via `badge_size`.
pub fn badge_radius(count: usize) -> f32 {
    if count <= 1 {
        4.5
    } else {
        let label_len = badge_text(count).len();
        let radius = (label_len as f32 * 3.3 + 5.0).max(10.0);
        if label_len >= 3 { radius + 4.0 } else { radius }
    }
}

/// Drawn badge size (width × height, logical px). Badges with 3+
/// character labels are short stadium pills: the +4px radius padding
/// goes only into the width (height keeps the un-padded diameter), so
/// `99+` stays wider than tall instead of growing into a big circle.
pub fn badge_size(count: usize) -> egui::Vec2 {
    let radius = badge_radius(count);
    if count > 1 && badge_text(count).len() >= 3 {
        egui::vec2(radius * 2.0, (radius * 2.0 - 8.0).max(radius))
    } else {
        egui::vec2(radius * 2.0, radius * 2.0)
    }
}

/// Hit-test radius for a bucket: at least the classic 12px hover
/// radius, or just outside the drawn badge.
pub fn bucket_hit_radius(count: usize) -> f32 {
    (badge_radius(count) + 4.0).max(12.0)
}

/// Partition `visible` photos (with screen positions aligned to the
/// same slice order) into buckets by greedy nearest-centroid merge
/// within `MERGE_RADIUS_PX`. Deterministic: members are processed in
/// (timestamp, path) order and each bucket's indices keep that order.
pub fn bucket_markers(
    photos: &[GeoPhoto],
    visible: &[u32],
    screen_positions: &[egui::Pos2],
    current: Option<&Path>,
) -> Vec<MarkerBucket> {
    struct Acc {
        mercator_sum: [f64; 2],
        screen_sum: [f32; 2],
        count: usize,
        indices: Vec<u32>,
        contains_current: bool,
    }
    let mut entries: Vec<(u32, egui::Pos2)> = visible
        .iter()
        .copied()
        .zip(screen_positions.iter().copied())
        .collect();
    entries.sort_by(|a, b| {
        let pa = &photos[a.0 as usize];
        let pb = &photos[b.0 as usize];
        pa.timestamp
            .cmp(&pb.timestamp)
            .then_with(|| pa.path.cmp(&pb.path))
    });
    // Grid hash over bucket centroids (cell = merge radius): only the
    // 3x3 neighbouring cells can hold a centroid within merge distance,
    // so the per-photo scan stays local instead of O(visible x buckets)
    // at world zoom on large libraries. A bucket is re-hashed whenever
    // its centroid drifts into a new cell.
    let cell_of = |pos: egui::Pos2| -> (i32, i32) {
        (
            (pos.x / MERGE_RADIUS_PX).floor() as i32,
            (pos.y / MERGE_RADIUS_PX).floor() as i32,
        )
    };
    let centroid_of = |acc: &Acc| {
        egui::pos2(
            acc.screen_sum[0] / acc.count as f32,
            acc.screen_sum[1] / acc.count as f32,
        )
    };
    let mut accs: Vec<Acc> = Vec::new();
    let mut grid: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    for (index, pos) in entries {
        let photo = &photos[index as usize];
        let (cx, cy) = cell_of(pos);
        let mut best: Option<(usize, f32)> = None;
        for dy in -1..=1 {
            for dx in -1..=1 {
                if let Some(cell_accs) = grid.get(&(cx + dx, cy + dy)) {
                    for &i in cell_accs {
                        let dist = pos.distance(centroid_of(&accs[i]));
                        if dist <= MERGE_RADIUS_PX && best.is_none_or(|(_, d)| dist < d) {
                            best = Some((i, dist));
                        }
                    }
                }
            }
        }
        let contains = current.is_some_and(|path| photo.path.as_path() == path);
        match best {
            Some((i, _)) => {
                let old_cell = cell_of(centroid_of(&accs[i]));
                let acc = &mut accs[i];
                acc.mercator_sum[0] += photo.mercator[0];
                acc.mercator_sum[1] += photo.mercator[1];
                acc.screen_sum[0] += pos.x;
                acc.screen_sum[1] += pos.y;
                acc.count += 1;
                acc.indices.push(index);
                acc.contains_current |= contains;
                let new_cell = cell_of(centroid_of(acc));
                if new_cell != old_cell {
                    if let Some(cell_accs) = grid.get_mut(&old_cell) {
                        cell_accs.retain(|&a| a != i);
                    }
                    grid.entry(new_cell).or_default().push(i);
                }
            }
            None => {
                let i = accs.len();
                accs.push(Acc {
                    mercator_sum: photo.mercator,
                    screen_sum: [pos.x, pos.y],
                    count: 1,
                    indices: vec![index],
                    contains_current: contains,
                });
                grid.entry(cell_of(pos)).or_default().push(i);
            }
        }
    }
    accs.into_iter()
        .map(|acc| {
            let n = acc.count as f64;
            MarkerBucket {
                anchor_mercator: [acc.mercator_sum[0] / n, acc.mercator_sum[1] / n],
                screen_pos: egui::pos2(
                    acc.screen_sum[0] / acc.count as f32,
                    acc.screen_sum[1] / acc.count as f32,
                ),
                photo_indices: acc.indices,
                contains_current: acc.contains_current,
            }
        })
        .collect()
}

/// Drop indices whose photo timestamp is outside `range` (inclusive).
/// The caller dismisses a pinned stack when this empties it.
pub fn retain_in_range(indices: &mut Vec<u32>, photos: &[GeoPhoto], range: (i64, i64)) {
    indices.retain(|&index| {
        photos
            .get(index as usize)
            .is_some_and(|photo| photo.timestamp >= range.0 && photo.timestamp <= range.1)
    });
}

/// Cache key mirroring the heatmap's: quantized viewport bounds
/// (same `CACHE_CELL`), time range, photo generation, and the current
/// photo (for `contains_current`).
#[derive(Clone, Debug, PartialEq)]
pub struct MarkerCacheKey {
    pub min: [f64; 2],
    pub max: [f64; 2],
    pub time_range: (i64, i64),
    pub generation: u64,
    pub current: Option<PathBuf>,
}

pub fn marker_cache_key(
    min: [f64; 2],
    max: [f64; 2],
    time_range: (i64, i64),
    generation: u64,
    current: Option<&Path>,
) -> MarkerCacheKey {
    let quantize = |v: f64| {
        (v.clamp(0.0, 1.0) / crate::map::heatmap::CACHE_CELL).floor()
            * crate::map::heatmap::CACHE_CELL
    };
    MarkerCacheKey {
        min: [quantize(min[0]), quantize(min[1])],
        max: [quantize(max[0]), quantize(max[1])],
        time_range,
        generation,
        current: current.map(Path::to_path_buf),
    }
}

/// Cached buckets for a viewport. Free function (like
/// `points_for_viewport`) so the map closure can call it with disjoint
/// field borrows. `screen_positions` aligns with the index's
/// `query_viewport` result and is only consumed on a cache miss.
#[allow(clippy::too_many_arguments)] // mirrors points_for_viewport + current photo
pub fn buckets_for_viewport(
    index: &SpatialIndex,
    min: [f64; 2],
    max: [f64; 2],
    time_range: (i64, i64),
    generation: u64,
    current: Option<&Path>,
    screen_positions: &[egui::Pos2],
    cache: &mut Option<(MarkerCacheKey, Arc<Vec<MarkerBucket>>)>,
) -> Arc<Vec<MarkerBucket>> {
    let key = marker_cache_key(min, max, time_range, generation, current);
    if let Some((cached_key, buckets)) = cache
        && *cached_key == key
    {
        return Arc::clone(buckets);
    }
    let visible = index.query_viewport(min, max, time_range);
    let buckets = Arc::new(bucket_markers(
        index.photos(),
        &visible,
        screen_positions,
        current,
    ));
    *cache = Some((key, Arc::clone(&buckets)));
    buckets
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use crate::map::spatial::GeoPhoto;

    use super::{
        badge_radius, badge_size, badge_text, bucket_markers, marker_cache_key, retain_in_range,
    };

    fn photo(name: &str, timestamp: i64, mercator: [f64; 2]) -> GeoPhoto {
        GeoPhoto {
            path: PathBuf::from(name),
            lat: 0.0,
            lon: 0.0,
            mercator,
            timestamp,
            orientation: 1,
        }
    }

    #[test]
    fn co_located_points_merge_sorted_by_timestamp_then_path() {
        let photos = vec![
            photo("z.jpg", 100, [0.5, 0.5]),
            photo("a.jpg", 100, [0.5, 0.5]),
            photo("m.jpg", 50, [0.5, 0.5]),
        ];
        // visible order shuffled; positions within a few px of each other
        let positions = [
            egui::pos2(101.0, 100.0),
            egui::pos2(100.0, 101.0),
            egui::pos2(100.0, 100.0),
        ];
        let buckets = bucket_markers(&photos, &[0, 1, 2], &positions, Some(Path::new("a.jpg")));
        assert_eq!(buckets.len(), 1, "co-located points merge into one bucket");
        let bucket = &buckets[0];
        // (timestamp, path): m(50) < a(100) < z(100)
        assert_eq!(bucket.photo_indices, vec![2, 1, 0]);
        assert_eq!(bucket.anchor_mercator, [0.5, 0.5]);
        assert!(bucket.contains_current);
    }

    #[test]
    fn points_beyond_merge_radius_stay_distinct() {
        let photos = vec![
            photo("a.jpg", 300, [0.0, 0.0]),
            photo("b.jpg", 200, [0.5, 0.0]),
            photo("c.jpg", 100, [1.0, 0.0]),
        ];
        let positions = [
            egui::pos2(0.0, 0.0),
            egui::pos2(100.0, 0.0), // > MERGE_RADIUS_PX from a
            egui::pos2(112.0, 0.0), // exactly 12 from b -> merges with b
        ];
        let buckets = bucket_markers(&photos, &[0, 1, 2], &positions, None);
        assert_eq!(buckets.len(), 2);
        // b(200) before c(100)? Indices sorted by (timestamp, path):
        // the merged bucket holds b then c by timestamp (c=100 first).
        let merged = buckets.iter().find(|b| b.photo_indices.len() == 2).unwrap();
        assert_eq!(merged.photo_indices, vec![2, 1], "c(100) before b(200)");
        assert!(!buckets[0].contains_current);
        // Mean anchor of the merged pair.
        assert_eq!(merged.anchor_mercator, [0.75, 0.0]);
    }

    #[test]
    fn badge_text_and_radius() {
        assert_eq!(badge_text(2), "2");
        assert_eq!(badge_text(9), "9");
        assert_eq!(badge_text(10), "10");
        assert_eq!(badge_text(99), "99");
        assert_eq!(badge_text(100), "99+");
        assert_eq!(badge_text(500), "99+");
        assert_eq!(badge_radius(1), 4.5);
        assert!(badge_radius(2) >= 10.0, "badge ~20px diameter");
        assert!(badge_radius(100) > badge_radius(99));
        assert!(badge_radius(99) > badge_radius(9));
        // 3-char labels get +4px of horizontal padding in the radius so
        // the `+` clears the stroke (stadium pill, see badge_size).
        assert!(
            (badge_radius(100) - 18.9).abs() < 0.01,
            "99+ radius {}",
            badge_radius(100)
        );
        let size_99 = badge_size(99);
        assert!((size_99.x - 23.2).abs() < 0.05, "99 size {size_99:?}");
        assert!((size_99.y - 23.2).abs() < 0.05, "99 size {size_99:?}");
        let size_99plus = badge_size(100);
        assert!(
            (size_99plus.x - 37.8).abs() < 0.05,
            "99+ size {size_99plus:?}"
        );
        assert!(
            (size_99plus.y - 29.8).abs() < 0.05,
            "99+ size {size_99plus:?}"
        );
        assert!(size_99plus.x > size_99plus.y, "99+ is a wide stadium pill");
        assert_eq!(badge_size(1), egui::vec2(9.0, 9.0));
    }

    #[test]
    fn retain_in_range_trims_by_timestamp() {
        let photos = vec![
            photo("a.jpg", 10, [0.0, 0.0]),
            photo("b.jpg", 100, [0.0, 0.0]),
            photo("c.jpg", 500, [0.0, 0.0]),
        ];
        let mut indices = vec![0, 1, 2];
        retain_in_range(&mut indices, &photos, (50, 200));
        assert_eq!(indices, vec![1]);
        retain_in_range(&mut indices, &photos, (1000, 2000));
        assert!(indices.is_empty(), "caller dismisses when empty");
    }

    #[test]
    fn marker_cache_key_quantizes_and_includes_current() {
        let base = marker_cache_key(
            [0.1001, 0.2002],
            [0.5001, 0.6001],
            (0, 100),
            7,
            Some(Path::new("a.jpg")),
        );
        // Same quantized cells, same everything else -> equal.
        let same_cell = marker_cache_key(
            [0.1004, 0.2008],
            [0.5004, 0.6004],
            (0, 100),
            7,
            Some(Path::new("a.jpg")),
        );
        assert_eq!(base, same_cell);
        // Different generation or current photo -> miss.
        let other_gen = marker_cache_key(
            [0.1001, 0.2002],
            [0.5001, 0.6001],
            (0, 100),
            8,
            Some(Path::new("a.jpg")),
        );
        assert_ne!(base, other_gen);
        let other_current = marker_cache_key(
            [0.1001, 0.2002],
            [0.5001, 0.6001],
            (0, 100),
            7,
            Some(Path::new("b.jpg")),
        );
        assert_ne!(base, other_current);
    }
}
